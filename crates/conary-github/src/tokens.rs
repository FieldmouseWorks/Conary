//! Where the API's tokens come from: one token for every repository, or a
//! command that prints one for the repository it's asked about. A GitHub
//! App's tokens are the second kind: each is for one installation, one
//! owner's repositories, and the ledger reads one owner's and writes its
//! anchor in another's.

use std::collections::HashMap;
use std::io::{Read as _, Seek as _};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::api::{ApiCause, ApiError};

/// How long a token the command printed is used before it's asked again. A
/// token it prints must stay good at least this long.
pub const KEPT: Duration = Duration::from_secs(5 * 60);

/// How long an external token command may run before it is killed.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum bytes read from a token command's stdout.
const MAX_STDOUT: u64 = 64 * 1024;

/// The command's exit status when GitHub can't be asked just now, as cn's own.
const UNAVAILABLE: i32 = 75;

pub struct Tokens(Source);

enum Source {
    Given(String),
    Command {
        argv: Vec<String>,
        kept_for: Duration,
        timeout: Duration,
        kept: Mutex<HashMap<String, (String, Instant)>>,
    },
}

impl Tokens {
    /// One token for every repository.
    pub fn given(token: impl Into<String>) -> Self {
        Self(Source::Given(token.into()))
    }

    /// `command` is a program and its arguments, split on whitespace and run
    /// without a shell, with the repository (OWNER/NAME) added as its last
    /// argument. It prints the token, and exits 75 when GitHub can't be asked
    /// just now; its own messages go to stderr, which is the caller's.
    pub fn command(command: &str) -> Result<Self, ApiError> {
        Self::kept_for(command, KEPT)
    }

    fn kept_for(command: &str, kept_for: Duration) -> Result<Self, ApiError> {
        Self::with_limits(command, kept_for, TIMEOUT)
    }

    fn with_limits(command: &str, kept_for: Duration, timeout: Duration) -> Result<Self, ApiError> {
        let argv: Vec<String> = command.split_whitespace().map(str::to_owned).collect();
        if argv.is_empty() {
            return Err(ApiError::new("the token command is empty"));
        }
        Ok(Self(Source::Command {
            argv,
            kept_for,
            timeout,
            kept: Mutex::new(HashMap::new()),
        }))
    }

    /// The token for `repo` (OWNER/NAME).
    pub fn of(&self, repo: &str) -> Result<String, ApiError> {
        match &self.0 {
            Source::Given(token) => Ok(token.clone()),
            Source::Command {
                argv,
                kept_for,
                timeout,
                kept,
            } => {
                let key = repo.to_ascii_lowercase();
                {
                    let kept = kept.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some((token, at)) = kept.get(&key)
                        && at.elapsed() < *kept_for
                    {
                        return Ok(token.clone());
                    }
                }
                let token = run(argv, repo, *timeout)?;
                let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
                kept.insert(key, (token.clone(), Instant::now()));
                Ok(token)
            }
        }
    }
}

/// Ensures every exit path (timeout, a failed exit check, oversized stdout,
/// wrapper exit with lingering background descendants, or panic) kills the
/// entire spawned process group and reaps the direct child, exactly once and
/// never after the child was reaped: a reaped child's group ID is free for
/// another group to take.
struct ChildGroup(Option<Child>);

impl ChildGroup {
    /// Whether the child has exited, leaving it unreaped.
    fn exited(&self) -> std::io::Result<bool> {
        match &self.0 {
            Some(child) => conary_core::group::exited(child),
            None => Ok(true),
        }
    }

    /// Kills what is left of the group, reaps the child, and gives its status.
    fn end(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let mut child = self
            .0
            .take()
            .ok_or_else(|| std::io::Error::other("already ended"))?;
        conary_core::group::kill(&mut child);
        // The kill reaped it; this reads the status it kept.
        child.wait()
    }
}

impl Drop for ChildGroup {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            conary_core::group::kill(child);
        }
    }
}

/// What the command printed for `repo`: one token, nothing else. Errors name
/// the program and the repository, never the program's arguments (a
/// credential can be one) or what it printed.
fn run(argv: &[String], repo: &str, timeout: Duration) -> Result<String, ApiError> {
    let asked = format!("the token command ({}) for {repo}", argv[0]);
    // Unnamed file-backed stdout avoids leaving a pipe reader blocked when a
    // descendant inherits stdout, and lets us bound output while it runs.
    let mut output = tempfile::tempfile()
        .map_err(|e| ApiError::new(format!("{asked}: {e}")).with_cause(ApiCause::TokenFailed))?;
    let stdout = output
        .try_clone()
        .map_err(|e| ApiError::new(format!("{asked}: {e}")).with_cause(ApiCause::TokenFailed))?;
    let mut child = {
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .arg(repo)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::inherit());
        // Its own process group, so ending it ends whatever it started too.
        ChildGroup(Some(conary_core::group::spawn(&mut command).map_err(
            |e| ApiError::new(format!("{asked}: {e}")).with_cause(ApiCause::TokenFailed),
        )?))
    };

    let deadline = Instant::now() + timeout;
    let mut poll = Duration::from_millis(1);
    loop {
        match child.exited() {
            Ok(true) => break,
            Ok(false) => {
                let len = output
                    .metadata()
                    .map_err(|e| {
                        ApiError::new(format!("{asked}: {e}")).with_cause(ApiCause::TokenFailed)
                    })?
                    .len();
                if len > MAX_STDOUT {
                    return Err(ApiError::new(format!("{asked}: printed no token"))
                        .with_cause(ApiCause::TokenFailed));
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(ApiError::unavailable(
                        ApiCause::Timeout,
                        format!("{asked}: timed out"),
                    ));
                }
                std::thread::sleep(poll.min(deadline - now));
                poll = (poll * 2).min(Duration::from_millis(25));
            }
            Err(e) => {
                return Err(
                    ApiError::new(format!("{asked}: {e}")).with_cause(ApiCause::TokenFailed)
                );
            }
        }
    }
    // Tear down any lingering descendants in the group before reading stdout,
    // while the exited child still holds the group's ID.
    let status = child
        .end()
        .map_err(|e| ApiError::new(format!("{asked}: {e}")).with_cause(ApiCause::TokenFailed))?;

    match status.code() {
        Some(0) => {}
        Some(UNAVAILABLE) => {
            return Err(ApiError::unavailable(
                ApiCause::TokenUnavailable,
                format!("{asked}: exit 75"),
            ));
        }
        _ => {
            return Err(
                ApiError::new(format!("{asked}: {status}")).with_cause(ApiCause::TokenFailed)
            );
        }
    }

    output
        .rewind()
        .map_err(|e| ApiError::new(format!("{asked}: {e}")).with_cause(ApiCause::TokenFailed))?;
    let mut stdout_bytes = Vec::new();
    output
        .take(MAX_STDOUT + 1)
        .read_to_end(&mut stdout_bytes)
        .map_err(|e| ApiError::new(format!("{asked}: {e}")).with_cause(ApiCause::TokenFailed))?;
    if stdout_bytes.len() as u64 > MAX_STDOUT {
        return Err(
            ApiError::new(format!("{asked}: printed no token")).with_cause(ApiCause::TokenFailed)
        );
    }
    let token = String::from_utf8(stdout_bytes).unwrap_or_default();
    let token = token.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return Err(
            ApiError::new(format!("{asked}: printed no token")).with_cause(ApiCause::TokenFailed)
        );
    }
    Ok(token.to_owned())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A token command at `dir/token` that runs `body` with /bin/sh. A child
    /// writes it: were it written here, a test on another thread forking at
    /// that moment would hold it open for writing until its exec, and running
    /// it would fail with ETXTBSY.
    pub(crate) fn script(dir: &std::path::Path, body: &str) -> String {
        let script = dir.join("token");
        let written = Command::new("/bin/sh")
            .arg("-c")
            .arg(r#"printf '#!/bin/sh\n%s\n' "$1" > "$0" && chmod 755 "$0""#)
            .arg(&script)
            .arg(body)
            .status()
            .unwrap();
        assert!(written.success(), "{written}");
        script.display().to_string()
    }

    /// A command that prints a new token each time it's run (a count kept in
    /// `dir`) for the repository it's given, after `then`.
    fn counting(dir: &std::path::Path, then: &str) -> String {
        script(
            dir,
            &format!(
                "{then}\nn=$(($(cat {count} 2>/dev/null || echo 0) + 1))\necho $n > {count}\necho \"t$n-$1\"",
                count = dir.join("count").display()
            ),
        )
    }

    #[test]
    fn a_given_token_is_every_repository_s() {
        let tokens = Tokens::given("t");
        assert_eq!(tokens.of("a/r").unwrap(), "t");
        assert_eq!(tokens.of("b/r").unwrap(), "t");
    }

    #[test]
    fn the_command_is_asked_for_each_repository_and_its_token_kept() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Tokens::command(&format!("{} extra", counting(dir.path(), ""))).unwrap();
        // Its arguments, then the repository.
        assert_eq!(tokens.of("a/r").unwrap(), "t1-extra");
        assert_eq!(tokens.of("a/r").unwrap(), "t1-extra");
        assert_eq!(tokens.of("b/r").unwrap(), "t2-extra");
        let tokens = Tokens::command(&counting(dir.path(), "")).unwrap();
        assert_eq!(tokens.of("b/r").unwrap(), "t3-b/r");
        assert_eq!(tokens.of("a/r").unwrap(), "t4-a/r");
        assert_eq!(tokens.of("b/r").unwrap(), "t3-b/r");
    }

    #[test]
    fn a_kept_token_is_asked_for_again_once_its_time_is_up() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Tokens::kept_for(&counting(dir.path(), ""), Duration::ZERO).unwrap();
        assert_eq!(tokens.of("a/r").unwrap(), "t1-a/r");
        assert_eq!(tokens.of("a/r").unwrap(), "t2-a/r");
    }

    #[test]
    fn exit_75_is_github_unavailable_and_any_other_failure_refused() {
        let dir = tempfile::tempdir().unwrap();
        let err = Tokens::command(&counting(dir.path(), "exit 75"))
            .unwrap()
            .of("a/r")
            .unwrap_err();
        assert!(err.unavailable, "{err}");
        for then in ["exit 1", "echo ghs_secret; exit 2"] {
            let err = Tokens::command(&counting(dir.path(), then))
                .unwrap()
                .of("a/r")
                .unwrap_err();
            assert!(!err.unavailable, "{then}: {err}");
            assert!(!err.to_string().contains("ghs_secret"), "{then}: {err}");
        }
        let err = Tokens::command("/nonexistent/token")
            .unwrap()
            .of("a/r")
            .unwrap_err();
        assert!(!err.unavailable, "{err}");
        // Nothing was kept from a failure.
        let tokens = Tokens::command(&counting(dir.path(), "[ -e $0.ok ] || exit 75")).unwrap();
        assert!(tokens.of("a/r").unwrap_err().unavailable);
        std::fs::write(format!("{}.ok", dir.path().join("token").display()), "").unwrap();
        assert_eq!(tokens.of("a/r").unwrap(), "t1-a/r");
    }

    #[test]
    fn no_failure_quotes_the_command_s_arguments() {
        // A credential can be one of them: `env KEY=... helper`.
        let secret = "ghs_argument";
        for then in ["", "exit 75", "exit 1", "exit 0"] {
            let dir = tempfile::tempdir().unwrap();
            let program = if then.is_empty() {
                "/nonexistent/token".to_owned()
            } else {
                counting(dir.path(), then)
            };
            let err = Tokens::command(&format!("{program} {secret}"))
                .unwrap()
                .of("a/r")
                .unwrap_err()
                .to_string();
            assert!(!err.contains(secret), "{then:?}: {err}");
            assert!(
                err.contains(&program) && err.contains("a/r"),
                "{then:?}: {err}"
            );
        }
    }

    #[test]
    fn anything_but_one_token_is_refused_without_quoting_it() {
        for printed in ["", "   ", "two words", "two\nlines"] {
            let dir = tempfile::tempdir().unwrap();
            let err = Tokens::command(&script(dir.path(), &format!("printf '{printed}'")))
                .unwrap()
                .of("a/r")
                .unwrap_err();
            assert!(!err.unavailable, "{printed:?}: {err}");
            assert!(
                err.to_string().contains("printed no token"),
                "{printed:?}: {err}"
            );
            assert!(!err.to_string().contains("words"), "{err}");
        }
    }

    #[test]
    fn an_empty_command_is_refused() {
        for command in ["", "  "] {
            assert!(Tokens::command(command).is_err(), "{command:?}");
        }
    }

    #[test]
    fn repo_cache_keys_are_case_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Tokens::command(&counting(dir.path(), "")).unwrap();
        let first = tokens.of("FieldmouseWorks/Conary").unwrap();
        assert_eq!(tokens.of("fieldmouseworks/conary").unwrap(), first);
        assert_eq!(tokens.of("FIELDMOUSEWORKS/CONARY").unwrap(), first);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("count"))
                .unwrap()
                .trim(),
            "1"
        );
    }

    #[test]
    fn mutex_is_released_while_running_external_token_command() {
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let release = dir.path().join("release");
        let cmd = script(
            dir.path(),
            &format!(
                "if [ \"$1\" = \"slow/repo\" ]; then\n\
                 touch {started}\n\
                 while [ ! -e {release} ]; do sleep 0.01; done\n\
                 echo slow-token\n\
                 else\n\
                 echo cached-token\n\
                 fi",
                started = started.display(),
                release = release.display(),
            ),
        );
        let tokens = Arc::new(Tokens::with_limits(&cmd, KEPT, Duration::from_secs(5)).unwrap());
        assert_eq!(tokens.of("cached/repo").unwrap(), "cached-token");

        let tokens_bg = Arc::clone(&tokens);
        let slow = std::thread::spawn(move || tokens_bg.of("slow/repo"));

        // Wait until the slow external command has actually started.
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while !started.exists() {
            assert!(
                Instant::now() < wait_deadline,
                "slow token command never started"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // If the cache mutex were held across command execution, this call
        // would deadlock because only releasing it creates the `release` file.
        assert_eq!(tokens.of("CACHED/REPO").unwrap(), "cached-token");
        std::fs::write(&release, b"go").unwrap();

        assert_eq!(slow.join().unwrap().unwrap(), "slow-token");
    }

    #[test]
    fn a_hanging_token_command_times_out_and_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = script(dir.path(), "exec sleep 60");
        let secret = "ghs_secret_arg";
        let tokens =
            Tokens::with_limits(&format!("{cmd} {secret}"), KEPT, Duration::from_millis(150))
                .unwrap();
        let start = Instant::now();
        let err = tokens.of("o/r").unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "timeout took too long: {:?}",
            start.elapsed()
        );
        assert!(err.unavailable, "{err}");
        assert_eq!(err.cause(), Some(&ApiCause::Timeout));
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(err.to_string().contains("o/r"), "{err}");
        assert!(!err.to_string().contains(secret), "{err}");
    }

    #[test]
    fn a_non_exec_wrapper_timeout_kills_its_descendant_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let marker = dir.path().join("survived");
        // Non-exec wrapper: /bin/sh spawns a child sh that inherits stdout and
        // sleeps before touching `marker`. Killing only the direct wrapper PID
        // leaves the child alive to create `marker` and hold stdout open.
        let cmd = script(
            dir.path(),
            &format!(
                "sh -c 'touch \"{started}\"; sleep 0.8; touch \"{marker}\"'",
                started = started.display(),
                marker = marker.display(),
            ),
        );
        let tokens = Tokens::with_limits(&cmd, KEPT, Duration::from_millis(250)).unwrap();
        let start = Instant::now();
        let err = tokens.of("o/r").unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "timeout took too long: {:?}",
            start.elapsed()
        );
        assert!(err.unavailable, "{err}");
        assert_eq!(err.cause(), Some(&ApiCause::Timeout));
        assert!(started.exists(), "descendant never started before timeout");
        let until = Instant::now() + Duration::from_millis(1100);
        while Instant::now() < until {
            assert!(
                !marker.exists(),
                "descendant outlived the timed-out token command"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn a_wrapper_with_a_background_descendant_inheriting_stdout_neither_blocks_nor_leaks() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("survived");
        // Background descendant inherits stdout and outlives the wrapper's exit.
        // With a pipe + reader thread this blocks waiting for EOF and leaks the
        // descendant; with a tempfile + process-group kill it returns promptly
        // and terminates the descendant.
        let cmd = script(
            dir.path(),
            &format!(
                "(sleep 0.6; touch \"{marker}\") &\necho ghs_ok",
                marker = marker.display(),
            ),
        );
        let tokens = Tokens::with_limits(&cmd, KEPT, Duration::from_millis(400)).unwrap();
        let start = Instant::now();
        let token = tokens.of("o/r").unwrap();
        assert_eq!(token, "ghs_ok");
        assert!(
            start.elapsed() < Duration::from_millis(300),
            "token command blocked on descendant holding stdout: {:?}",
            start.elapsed()
        );
        let until = Instant::now() + Duration::from_millis(900);
        while Instant::now() < until {
            assert!(
                !marker.exists(),
                "background descendant outlived the token command"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        // Same when the wrapper exits non-zero: its descendant is still killed.
        let marker_err = dir.path().join("survived_err");
        let cmd_err = script(
            dir.path(),
            &format!(
                "(sleep 0.6; touch \"{marker}\") &\nexit 1",
                marker = marker_err.display(),
            ),
        );
        let tokens_err = Tokens::with_limits(&cmd_err, KEPT, Duration::from_secs(2)).unwrap();
        let err = tokens_err.of("o/r").unwrap_err();
        assert_eq!(err.cause(), Some(&ApiCause::TokenFailed));
        let until = Instant::now() + Duration::from_millis(900);
        while Instant::now() < until {
            assert!(
                !marker_err.exists(),
                "background descendant outlived failed token command"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn oversized_stdout_from_running_command_kills_process_group_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("survived");
        let cmd = script(
            dir.path(),
            &format!(
                "sh -c 'head -c 70000 /dev/zero; sleep 0.6; touch \"{marker}\"'",
                marker = marker.display(),
            ),
        );
        let tokens = Tokens::with_limits(&cmd, KEPT, Duration::from_secs(5)).unwrap();
        let start = Instant::now();
        let err = tokens.of("o/r").unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "oversized stdout did not terminate promptly: {:?}",
            start.elapsed()
        );
        assert_eq!(err.cause(), Some(&ApiCause::TokenFailed));
        assert!(err.to_string().contains("printed no token"), "{err}");
        let until = Instant::now() + Duration::from_millis(900);
        while Instant::now() < until {
            assert!(
                !marker.exists(),
                "descendant outlived oversized-stdout termination"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        // Oversized stdout followed by an immediate exit 0 is also refused.
        let dir2 = tempfile::tempdir().unwrap();
        let fast = script(dir2.path(), "head -c 70000 /dev/zero");
        let err = Tokens::with_limits(&fast, KEPT, Duration::from_secs(5))
            .unwrap()
            .of("o/r")
            .unwrap_err();
        assert_eq!(err.cause(), Some(&ApiCause::TokenFailed));
        assert!(err.to_string().contains("printed no token"), "{err}");
    }
}
