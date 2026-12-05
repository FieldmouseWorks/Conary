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

use super::{CONTRACTS, Failure, Request, Response, version};
use std::io::{self, Read, Write};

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
