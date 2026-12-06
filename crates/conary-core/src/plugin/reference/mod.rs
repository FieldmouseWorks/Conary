//! Distro-agnostic standalone reference plugins speaking `conary-plugin v5`.
//!
//! These executables are intentionally minimal:
//! - [`proof`] runs user-configured shell commands against an isolated checkout
//!   of the exact requested Git tree for `proof` and `prepare`.
//! - [`cmd`] wraps user-configured commands for `review`, `fix`, `judge`, and
//!   optionally `job`, enforcing the `conary-plugin v5` wire contract,
//!   negotiated provenance, and independent sessions.

pub mod cmd;
pub mod proof;

use super::{CONTRACTS, Context, Execution, Failure, Request, Response, version};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::process::{Command, ExitStatus};

/// Maximum bytes retained per stream when capturing diagnostic or Git output.
pub(crate) const MAX_CAPTURE_BYTES: usize = 64 * 1024;
/// Maximum stdout bytes accepted from a wrapped `conary-cmd-plugin` command.
pub(crate) const MAX_CMD_STDOUT_BYTES: usize = 1024 * 1024;
const PIPE_CHUNK_BYTES: usize = 8192;

/// How a bounded pipe reader retains bytes while draining the child to EOF.
#[derive(Clone, Copy, Debug)]
pub(crate) enum CaptureMode {
    /// Keep at most the last `usize` bytes (for logs and failure tails).
    Tail(usize),
    /// Keep at most the first `usize` bytes (for structured payloads with a hard cap).
    Prefix(usize),
}

/// Output captured from a subprocess with strictly bounded memory per stream.
pub(crate) struct BoundedOutput {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) stdout_truncated: bool,
    pub(crate) stderr_truncated: bool,
}

/// Spawns `cmd`, drains any piped stdout and stderr concurrently with bounded
/// retention so the child cannot deadlock on a full pipe or exhaust memory,
/// and waits for the child to exit.
pub(crate) fn run_bounded(
    cmd: &mut Command,
    stdout_mode: CaptureMode,
    stderr_mode: CaptureMode,
) -> io::Result<BoundedOutput> {
    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let (stdout_res, stderr_res) = std::thread::scope(|scope| {
        let stdout_handle =
            stdout_pipe.map(|pipe| scope.spawn(move || drain_bounded(pipe, stdout_mode)));
        let stderr_res = match stderr_pipe {
            Some(pipe) => drain_bounded(pipe, stderr_mode),
            None => Ok((Vec::new(), false)),
        };
        let stdout_res = match stdout_handle {
            Some(handle) => handle
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("stdout reader thread panicked"))),
            None => Ok((Vec::new(), false)),
        };
        (stdout_res, stderr_res)
    });

    let status = child.wait()?;
    let (stdout, stdout_truncated) = stdout_res?;
    let (stderr, stderr_truncated) = stderr_res?;
    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

fn drain_bounded(mut reader: impl Read, mode: CaptureMode) -> io::Result<(Vec<u8>, bool)> {
    let mut chunk = [0u8; PIPE_CHUNK_BYTES];
    match mode {
        CaptureMode::Tail(max_bytes) => {
            let mut buf = VecDeque::new();
            let mut truncated = false;
            loop {
                let n = reader.read(&mut chunk)?;
                if n == 0 {
                    break;
                }
                if max_bytes == 0 {
                    truncated = true;
                    continue;
                }
                if n >= max_bytes {
                    buf.clear();
                    buf.extend(&chunk[n - max_bytes..n]);
                    truncated = true;
                } else {
                    let excess = (buf.len() + n).saturating_sub(max_bytes);
                    if excess > 0 {
                        buf.drain(..excess);
                        truncated = true;
                    }
                    buf.extend(&chunk[..n]);
                }
            }
            Ok((buf.into_iter().collect(), truncated))
        }
        CaptureMode::Prefix(max_bytes) => {
            let mut buf = Vec::new();
            let mut truncated = false;
            loop {
                let n = reader.read(&mut chunk)?;
                if n == 0 {
                    break;
                }
                let remaining = max_bytes.saturating_sub(buf.len());
                if remaining > 0 {
                    let take = n.min(remaining);
                    buf.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Ok((buf, truncated))
        }
    }
}

/// Reads one `conary-plugin` JSON request from `reader` and verifies its
/// contract string is known.
pub(crate) fn read_request(mut reader: impl Read) -> Result<Request, Failure> {
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf)?;
    let request: Request = serde_json::from_slice(&buf)
        .map_err(|e| Failure(format!("invalid plugin request JSON: {e}")))?;
    if version(&request.contract).is_none() {
        return Err(Failure(format!(
            "unsupported plugin contract: {}",
            request.contract
        )));
    }
    Ok(request)
}

/// Verifies v5 negotiated provenance (when present) and writes one compact JSON
/// response followed by a newline to `writer`.
pub(crate) fn write_response(
    request: &Request,
    response: &Response,
    mut writer: impl Write,
) -> Result<(), Failure> {
    if let Some(execution) = &response.execution
        && let Context::Continue { session } = &execution.context
        && (session.trim().is_empty() || response.by.session.as_deref() != Some(session.as_str()))
    {
        return Err(Failure(
            "continuation response session does not match execution context".into(),
        ));
    }
    if let Some(negotiated) = &request.negotiated {
        let execution = request
            .execution
            .as_ref()
            .ok_or_else(|| Failure("missing execution on v5 work request".into()))?;
        let provenance = response
            .provenance()
            .ok_or_else(|| Failure("missing execution provenance on v5 work response".into()))?;
        negotiated.verify(execution, &provenance)?;
    }
    serde_json::to_writer(&mut writer, response)
        .map_err(|e| Failure(format!("failed to encode plugin response: {e}")))?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

/// Every contract string the reference plugins advertise.
pub(crate) fn supported_versions() -> Vec<String> {
    CONTRACTS.map(String::from).to_vec()
}

/// Resolves `by.session` for any work response, preserving the requested
/// continuation session on `Context::Continue` and failing closed on blank or
/// mismatched continuation sessions.
pub(crate) fn resolve_session(
    execution: Option<&Execution>,
    reported_session: Option<String>,
    fallback_session: String,
) -> Result<String, Failure> {
    if let Some(Context::Continue { session: requested }) = execution.map(|e| &e.context) {
        if requested.trim().is_empty() {
            return Err(Failure("continuation session must not be blank".into()));
        }
        return match reported_session {
            None => Ok(requested.clone()),
            Some(returned) if returned == *requested => Ok(returned),
            Some(_) => Err(Failure(
                "wrapped command returned a session that differs from the requested continuation session"
                    .into(),
            )),
        };
    }
    Ok(reported_session.unwrap_or(fallback_session))
}

/// Generates a fresh, nonblank, collision-resistant session ID prefixed with
/// `prefix`.
pub(crate) fn fresh_session(prefix: &str) -> Result<String, Failure> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|e| Failure(format!("failed to generate fresh session id: {e}")))?;
    let mut out = String::with_capacity(prefix.len() + 1 + bytes.len() * 2);
    out.push_str(prefix);
    out.push('-');
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

/// Runs a plugin entrypoint over stdio, printing any failure diagnostic to
/// stderr and returning an exit code suitable for `std::process::ExitCode`.
pub(crate) fn run_stdio_with(
    f: impl FnOnce(io::StdinLock<'_>, io::StdoutLock<'_>) -> Result<(), Failure>,
) -> std::process::ExitCode {
    let stdin = io::stdin();
    let stdout = io::stdout();
    match f(stdin.lock(), stdout.lock()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn run_bounded_drains_large_stdout_and_stderr_concurrently_without_deadlock() {
        let mut cmd = Command::new("/bin/sh");
        // Emit >2 MiB on both stdout and stderr concurrently, ending with known markers.
        cmd.args([
            "-c",
            "yes 1234567890abcdef1234567890abcdef | head -c 2200000; printf 'OUT_TAIL\\n'; \
             yes fedcba0987654321fedcba0987654321 | head -c 2200000 >&2; printf 'ERR_TAIL\\n' >&2",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        let out = run_bounded(
            &mut cmd,
            CaptureMode::Tail(MAX_CAPTURE_BYTES),
            CaptureMode::Tail(MAX_CAPTURE_BYTES),
        )
        .unwrap();
        assert!(out.status.success());
        assert!(out.stdout_truncated);
        assert!(out.stderr_truncated);
        assert_eq!(out.stdout.len(), MAX_CAPTURE_BYTES);
        assert_eq!(out.stderr.len(), MAX_CAPTURE_BYTES);
        assert!(out.stdout.ends_with(b"OUT_TAIL\n"));
        assert!(out.stderr.ends_with(b"ERR_TAIL\n"));
    }

    #[test]
    fn run_bounded_prefix_enforces_hard_cap_and_marks_truncation() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf 'HEAD:'; yes x | head -c 65536"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let out = run_bounded(&mut cmd, CaptureMode::Prefix(1024), CaptureMode::Tail(0)).unwrap();
        assert!(out.status.success());
        assert!(out.stdout_truncated);
        assert_eq!(out.stdout.len(), 1024);
        assert!(out.stdout.starts_with(b"HEAD:"));
    }
}
