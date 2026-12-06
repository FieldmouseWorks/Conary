//! Standalone shell-command `proof` and `prepare` reference plugin.
//!
//! Reads configuration from the JSON file named by [`CONFIG_ENV`]. For every
//! real repository request, verifies the requested commit resolves to the exact
//! requested Git tree, checks out that tree into an isolated temporary worktree
//! without touching the operator's working directory, strips
//! [`crate::plugin::WAITING_ENV`] from every child process, and runs each
//! configured check command.
//!
//! Recognizes [`crate::plugin::REPOSITORY`] (`conary-test/plugin-conformance`)
//! without reading configuration, touching Git, or spawning shell commands.

use super::super::{
    Answer, Capabilities, CheckResult, Executed, Failure, Identity, Kind, REPOSITORY, Request,
    Response, Sandbox, Task, Verdict, WAITING_ENV, valid_git_oid, version,
};
use super::{
    BoundedOutput, CaptureMode, MAX_CAPTURE_BYTES, fresh_session, read_request, resolve_session,
    run_bounded, run_stdio_with, supported_versions, write_response,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Environment variable naming the JSON configuration file for
/// `conary-proof-plugin`.
pub const CONFIG_ENV: &str = "CONARY_PROOF_CONFIG";

const DEFAULT_ENGINE: &str = "conary-proof";
const DEFAULT_SHELL: &str = "/bin/sh";
const MAX_WHY_DETAIL: usize = 240;

const GIT_ENV_STRIP: [&str; 4] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
];

/// Configuration file for `conary-proof-plugin`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofConfig {
    #[serde(default = "default_engine")]
    pub engine: String,
    #[serde(default = "default_shell")]
    pub shell: String,
    #[serde(default)]
    pub repos: BTreeMap<String, RepoProofConfig>,
}

/// Configuration for one proof check: either a plain shell command string
/// (offline by default, `network: false`) or an object declaring `command` and
/// whether the check requires network access.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum CheckConfig {
    Command(String),
    Detailed(DetailedCheckConfig),
}

/// Detailed configuration for a proof check command.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetailedCheckConfig {
    pub command: String,
    #[serde(default)]
    pub network: bool,
}

impl CheckConfig {
    pub fn command(&self) -> &str {
        match self {
            Self::Command(cmd) => cmd,
            Self::Detailed(detail) => &detail.command,
        }
    }

    pub fn network(&self) -> bool {
        match self {
            Self::Command(_) => false,
            Self::Detailed(detail) => detail.network,
        }
    }
}

/// Per-repository checkout and check commands for `conary-proof-plugin`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoProofConfig {
    pub checkout: PathBuf,
    #[serde(default)]
    pub fetch: bool,
    pub checks: BTreeMap<String, CheckConfig>,
}

fn default_engine() -> String {
    DEFAULT_ENGINE.into()
}

fn default_shell() -> String {
    DEFAULT_SHELL.into()
}

impl Default for ProofConfig {
    fn default() -> Self {
        Self {
            engine: default_engine(),
            shell: default_shell(),
            repos: BTreeMap::new(),
        }
    }
}

impl ProofConfig {
    /// Parses and validates a JSON configuration string.
    pub fn parse(raw: &str) -> Result<Self, Failure> {
        let cfg: Self = serde_json::from_str(raw)
            .map_err(|e| Failure(format!("invalid {CONFIG_ENV} JSON: {e}")))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Loads configuration from `CONARY_PROOF_CONFIG` if set, or returns
    /// defaults (which satisfy `describe` and conformance fixtures while
    /// failing closed on any real repository).
    pub fn from_env() -> Result<Self, Failure> {
        match std::env::var_os(CONFIG_ENV) {
            None => Ok(Self::default()),
            Some(path) if path.is_empty() => Err(Failure(format!("{CONFIG_ENV} is empty"))),
            Some(path) => {
                let raw = std::fs::read_to_string(&path).map_err(|e| {
                    Failure(format!(
                        "failed to read {CONFIG_ENV} ({}): {e}",
                        Path::new(&path).display()
                    ))
                })?;
                Self::parse(&raw)
            }
        }
    }

    fn validate(&self) -> Result<(), Failure> {
        if self.engine.trim().is_empty() {
            return Err(Failure("proof plugin engine name must not be blank".into()));
        }
        if self.shell.trim().is_empty() {
            return Err(Failure("proof plugin shell must not be blank".into()));
        }
        for (repo, entry) in &self.repos {
            if repo.trim().is_empty() {
                return Err(Failure("proof plugin repo key must not be blank".into()));
            }
            if entry.checkout.as_os_str().is_empty() {
                return Err(Failure(format!(
                    "proof plugin checkout path for {repo} must not be empty"
                )));
            }
            if entry.checks.is_empty() {
                return Err(Failure(format!(
                    "proof plugin repo {repo} must configure at least one check"
                )));
            }
            for (name, check) in &entry.checks {
                if name.trim().is_empty() || check.command().trim().is_empty() {
                    return Err(Failure(format!(
                        "proof plugin check name and command for {repo} must not be blank"
                    )));
                }
            }
        }
        Ok(())
    }

    fn network(&self) -> bool {
        self.repos
            .values()
            .any(|r| r.fetch || r.checks.values().any(CheckConfig::network))
    }
}

/// Entrypoint for the `conary-proof-plugin` executable.
pub fn run_stdio() -> std::process::ExitCode {
    run_stdio_with(|stdin, stdout| {
        let config = ProofConfig::from_env()?;
        handle(stdin, stdout, &config)
    })
}

/// Processes a single `conary-plugin` request using `config`.
pub fn handle(reader: impl Read, writer: impl Write, config: &ProofConfig) -> Result<(), Failure> {
    let request = read_request(reader)?;
    let response = dispatch(&request, config)?;
    write_response(&request, &response, writer)
}

fn dispatch(request: &Request, config: &ProofConfig) -> Result<Response, Failure> {
    let contract = request.contract.clone();
    let v4 = version(&contract).is_some_and(|v| v >= 4);
    let execution = request.execution.as_ref().map(|e| Executed {
        model: None,
        effort: None,
        context: e.context.clone(),
    });
    let (session, answer) = match &request.task {
        Task::Describe => (
            None,
            Answer::Describe {
                versions: supported_versions(),
                kinds: vec![Kind::Proof],
                v2_kinds: vec![],
                v4_kinds: vec![Kind::Prepare],
                // A proof is always a program: never declare models.
                models: vec![],
                capabilities: Some(Capabilities {
                    sandbox: Sandbox::Needs,
                    network: config.network(),
                    devices: vec![],
                    mcp: false,
                }),
                meters: vec![],
            },
        ),
        Task::Prepare { repo, .. } if repo == REPOSITORY => (
            Some(resolve_session(
                request.execution.as_ref(),
                None,
                "conformance-prepare".into(),
            )?),
            Answer::Prepare {
                ready: true,
                slot: false,
                why: "Conformance fixture: no preparation needed".into(),
            },
        ),
        Task::Proof {
            repo, head, checks, ..
        } if repo == REPOSITORY => (
            Some(resolve_session(
                request.execution.as_ref(),
                None,
                "conformance-proof".into(),
            )?),
            Answer::Proof {
                head: v4.then(|| head.clone()),
                results: checks
                    .iter()
                    .map(|check| CheckResult {
                        verdict: if check == "fixture-fail" {
                            Verdict::Fail
                        } else {
                            Verdict::Pass
                        },
                        check: check.clone(),
                        why: "Conformance fixture result, not evidence".into(),
                    })
                    .collect(),
            },
        ),
        Task::Prepare {
            repo,
            head,
            tree,
            checks,
        } => {
            let answer = run_prepare(config, repo, head, tree, checks)?;
            let session = resolve_session(
                request.execution.as_ref(),
                None,
                fresh_session("proof-prepare")?,
            )?;
            (Some(session), answer)
        }
        Task::Proof {
            repo,
            head,
            tree,
            checks,
        } => {
            let answer = run_proof(config, repo, head, tree, checks, v4)?;
            let session =
                resolve_session(request.execution.as_ref(), None, fresh_session("proof")?)?;
            (Some(session), answer)
        }
        other => {
            return Err(Failure(format!(
                "conary-proof-plugin does not handle task kind {:?}",
                other.kind()
            )));
        }
    };
    Ok(Response {
        contract,
        by: Identity {
            engine: config.engine.clone(),
            session,
        },
        execution,
        answer,
    })
}

fn lookup_repo<'a>(
    config: &'a ProofConfig,
    repo: &str,
    checks: &[String],
) -> Result<&'a RepoProofConfig, Failure> {
    let entry = config.repos.get(repo).ok_or_else(|| {
        Failure(format!(
            "conary-proof-plugin: repo '{repo}' is not configured (set {CONFIG_ENV})"
        ))
    })?;
    if checks.is_empty() {
        return Err(Failure("proof request must name at least one check".into()));
    }
    for check in checks {
        if !entry.checks.contains_key(check) {
            return Err(Failure(format!(
                "conary-proof-plugin: check '{check}' is not configured for repo '{repo}'"
            )));
        }
    }
    Ok(entry)
}

fn run_prepare(
    config: &ProofConfig,
    repo: &str,
    head: &str,
    tree: &str,
    checks: &[String],
) -> Result<Answer, Failure> {
    let entry = lookup_repo(config, repo, checks)?;
    if !valid_git_oid(head) || !valid_git_oid(tree) {
        return Err(Failure(
            "prepare request requires full Git object IDs for head and tree".into(),
        ));
    }
    if !ensure_commit_present(entry, head)? {
        return Ok(Answer::Prepare {
            ready: false,
            slot: false,
            why: format!("commit {head} is not present in local checkout"),
        });
    }
    verify_commit_tree(&entry.checkout, head, tree)?;
    Ok(Answer::Prepare {
        ready: true,
        slot: true,
        why: format!("verified commit {head} matches tree {tree}"),
    })
}

fn run_proof(
    config: &ProofConfig,
    repo: &str,
    head: &str,
    tree: &str,
    checks: &[String],
    v4: bool,
) -> Result<Answer, Failure> {
    let entry = lookup_repo(config, repo, checks)?;
    if !valid_git_oid(tree) {
        return Err(Failure(
            "proof request requires a full Git object ID for tree".into(),
        ));
    }
    if !head.is_empty() && !valid_git_oid(head) {
        return Err(Failure(
            "proof request requires a full Git object ID for head".into(),
        ));
    }
    if !head.is_empty() {
        if !ensure_commit_present(entry, head)? {
            return Err(Failure(format!(
                "commit {head} is not present in checkout {}",
                entry.checkout.display()
            )));
        }
        verify_commit_tree(&entry.checkout, head, tree)?;
    }

    let mut results = Vec::with_capacity(checks.len());
    for check in checks {
        let check_cfg = entry
            .checks
            .get(check)
            .ok_or_else(|| Failure(format!("missing command for check '{check}'")))?;
        // Materialize a fresh checkout for each check so tracked edits or
        // untracked files left by one check can never affect the next.
        let materialized = if head.is_empty() {
            materialize_tree_only(&entry.checkout, tree)?
        } else {
            materialize_worktree(&entry.checkout, head, tree)?
        };
        let (verdict, why) = run_check_command(
            &config.shell,
            check_cfg.command(),
            materialized.workdir(),
            repo,
            head,
            tree,
            check,
        )?;
        results.push(CheckResult {
            check: check.clone(),
            verdict,
            why,
        });
    }

    Ok(Answer::Proof {
        head: v4.then(|| head.to_owned()),
        results,
    })
}

fn git_command() -> Command {
    let mut cmd = Command::new("git");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove(WAITING_ENV);
    for var in GIT_ENV_STRIP {
        cmd.env_remove(var);
    }
    cmd
}

fn run_git(cmd: &mut Command, action: &str) -> Result<BoundedOutput, Failure> {
    run_bounded(
        cmd,
        CaptureMode::Tail(MAX_CAPTURE_BYTES),
        CaptureMode::Tail(MAX_CAPTURE_BYTES),
    )
    .map_err(|e| Failure(format!("failed to run {action}: {e}")))
}

fn ensure_commit_present(entry: &RepoProofConfig, head: &str) -> Result<bool, Failure> {
    if commit_exists(&entry.checkout, head)? {
        return Ok(true);
    }
    if !entry.fetch {
        return Ok(false);
    }
    let mut cmd = git_command();
    cmd.arg("-C")
        .arg(&entry.checkout)
        .args(["fetch", "--no-tags", "origin", head]);
    let out = run_git(&mut cmd, "git fetch")?;
    if !out.status.success() {
        eprintln!(
            "conary-proof-plugin: git fetch origin {head} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return Ok(false);
    }
    commit_exists(&entry.checkout, head)
}

fn commit_exists(checkout: &Path, head: &str) -> Result<bool, Failure> {
    let spec = format!("{head}^{{commit}}");
    let mut cmd = git_command();
    cmd.arg("-C")
        .arg(checkout)
        .args(["rev-parse", "--verify", "--quiet", &spec]);
    let out = run_git(&mut cmd, "git rev-parse")?;
    Ok(out.status.success())
}

fn verify_commit_tree(checkout: &Path, head: &str, expected_tree: &str) -> Result<(), Failure> {
    let spec = format!("{head}^{{tree}}");
    let mut cmd = git_command();
    cmd.arg("-C")
        .arg(checkout)
        .args(["rev-parse", "--verify", "--quiet", &spec]);
    let out = run_git(&mut cmd, "git rev-parse")?;
    if !out.status.success() {
        return Err(Failure(format!(
            "failed to resolve tree for commit {head}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let actual_tree = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !actual_tree.eq_ignore_ascii_case(expected_tree) {
        return Err(Failure(format!(
            "tree mismatch: commit {head} has tree {actual_tree}, requested {expected_tree}"
        )));
    }
    Ok(())
}

struct MaterializedTree {
    _temp: tempfile::TempDir,
    workdir: PathBuf,
    worktree_checkout: Option<PathBuf>,
}

impl MaterializedTree {
    fn workdir(&self) -> &Path {
        &self.workdir
    }
}

impl Drop for MaterializedTree {
    fn drop(&mut self) {
        if let Some(checkout) = &self.worktree_checkout {
            let _ = git_command()
                .arg("-C")
                .arg(checkout)
                .args(["worktree", "remove", "--force"])
                .arg(&self.workdir)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn materialize_worktree(
    checkout: &Path,
    head: &str,
    expected_tree: &str,
) -> Result<MaterializedTree, Failure> {
    let temp = tempfile::tempdir()?;
    let workdir = temp.path().join("work");
    let mut cmd = git_command();
    cmd.arg("-C")
        .arg(checkout)
        .args(["worktree", "add", "--detach"])
        .arg(&workdir)
        .arg(head);
    let out = run_git(&mut cmd, "git worktree add")?;
    if !out.status.success() {
        return Err(Failure(format!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let guard = MaterializedTree {
        _temp: temp,
        workdir,
        worktree_checkout: Some(checkout.to_path_buf()),
    };
    verify_commit_tree(guard.workdir(), "HEAD", expected_tree)?;
    Ok(guard)
}

fn materialize_tree_only(checkout: &Path, tree: &str) -> Result<MaterializedTree, Failure> {
    let mut kind_cmd = git_command();
    kind_cmd
        .arg("-C")
        .arg(checkout)
        .args(["cat-file", "-t", tree]);
    let kind = run_git(&mut kind_cmd, "git cat-file")?;
    if !kind.status.success() || String::from_utf8_lossy(&kind.stdout).trim() != "tree" {
        return Err(Failure(format!(
            "tree {tree} is not present in checkout {}",
            checkout.display()
        )));
    }
    let mut git_dir_cmd = git_command();
    git_dir_cmd
        .arg("-C")
        .arg(checkout)
        .args(["rev-parse", "--path-format=absolute", "--git-dir"]);
    let git_dir_out = run_git(&mut git_dir_cmd, "git rev-parse --git-dir")?;
    if !git_dir_out.status.success() {
        return Err(Failure(format!(
            "failed to resolve git-dir for {}: {}",
            checkout.display(),
            String::from_utf8_lossy(&git_dir_out.stderr).trim()
        )));
    }
    let git_dir = PathBuf::from(String::from_utf8_lossy(&git_dir_out.stdout).trim());
    let temp = tempfile::tempdir()?;
    let workdir = temp.path().join("work");
    std::fs::create_dir(&workdir)?;
    let index_file = temp.path().join("index");

    let mut read_cmd = git_command();
    read_cmd
        .arg("--git-dir")
        .arg(&git_dir)
        .args(["read-tree", tree])
        .env("GIT_INDEX_FILE", &index_file);
    let read = run_git(&mut read_cmd, "git read-tree")?;
    if !read.status.success() {
        return Err(Failure(format!(
            "git read-tree failed: {}",
            String::from_utf8_lossy(&read.stderr).trim()
        )));
    }
    let mut populate_cmd = git_command();
    populate_cmd
        .arg("--git-dir")
        .arg(&git_dir)
        .arg("--work-tree")
        .arg(&workdir)
        .args(["checkout-index", "-a", "-f"])
        .env("GIT_INDEX_FILE", &index_file);
    let populate = run_git(&mut populate_cmd, "git checkout-index")?;
    if !populate.status.success() {
        return Err(Failure(format!(
            "git checkout-index failed: {}",
            String::from_utf8_lossy(&populate.stderr).trim()
        )));
    }
    Ok(MaterializedTree {
        _temp: temp,
        workdir,
        worktree_checkout: None,
    })
}

fn run_check_command(
    shell: &str,
    cmd_str: &str,
    workdir: &Path,
    repo: &str,
    head: &str,
    tree: &str,
    check: &str,
) -> Result<(Verdict, String), Failure> {
    let mut cmd = Command::new(shell);
    cmd.args(["-c", cmd_str])
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Security: never let untrusted check code see or spoof the slot-wait marker.
        .env_remove(WAITING_ENV)
        .env("CONARY_REPO", repo)
        .env("CONARY_HEAD", head)
        .env("CONARY_TREE", tree)
        .env("CONARY_CHECK", check);
    for var in GIT_ENV_STRIP {
        cmd.env_remove(var);
    }
    let out = run_bounded(
        &mut cmd,
        CaptureMode::Tail(MAX_CAPTURE_BYTES),
        CaptureMode::Tail(MAX_CAPTURE_BYTES),
    )
    .map_err(|e| {
        Failure(format!(
            "failed to spawn check '{check}' with '{shell}': {e}"
        ))
    })?;

    if !out.stderr.is_empty() {
        if out.stderr_truncated {
            eprintln!(
                "conary-proof-plugin [{check}] stderr (truncated to last {} bytes):\n{}",
                out.stderr.len(),
                String::from_utf8_lossy(&out.stderr)
            );
        } else {
            eprintln!(
                "conary-proof-plugin [{check}] stderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    if out.status.success() {
        Ok((Verdict::Pass, format!("check '{check}' passed (exit 0)")))
    } else {
        let code = out
            .status
            .code()
            .map_or_else(|| "terminated by signal".into(), |c| format!("exit {c}"));
        let detail = last_nonblank_line(&out.stderr).or_else(|| last_nonblank_line(&out.stdout));
        let why = match detail {
            Some(line) => format!("check '{check}' failed ({code}): {line}"),
            None => format!("check '{check}' failed ({code})"),
        };
        Ok((Verdict::Fail, why))
    }
}

fn last_nonblank_line(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let line = text.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    let mut clipped = String::new();
    for ch in line.chars().take(MAX_WHY_DETAIL) {
        clipped.push(ch);
    }
    Some(clipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_rejects_unknown_fields_and_empty_checks() {
        assert!(ProofConfig::parse(r#"{"unknown": 1}"#).is_err());
        assert!(
            ProofConfig::parse(r#"{"repos":{"o/r":{"checkout":"/tmp/r","checks":{}}}}"#).is_err()
        );
        assert!(ProofConfig::parse(r#"{"engine":"  ","repos":{}}"#).is_err());
        let ok = ProofConfig::parse(
            r#"{"repos":{"o/r":{"checkout":"/tmp/r","checks":{"test":"true"}}}}"#,
        )
        .unwrap();
        assert_eq!(ok.engine, DEFAULT_ENGINE);
        assert_eq!(ok.shell, DEFAULT_SHELL);
        assert!(!ok.network());
    }

    #[test]
    fn last_nonblank_line_clips_cleanly_on_utf8_boundaries() {
        let long = "é".repeat(MAX_WHY_DETAIL + 50);
        let clipped = last_nonblank_line(long.as_bytes()).unwrap();
        assert_eq!(clipped.chars().count(), MAX_WHY_DETAIL);
    }

    #[test]
    fn check_network_requirement_drives_advertised_network_capability() {
        let offline = ProofConfig::parse(
            r#"{"repos":{"o/r":{"checkout":"/tmp/r","fetch":false,"checks":{"unit":"true","lint":{"command":"true","network":false}}}}}"#,
        )
        .unwrap();
        assert!(!offline.network());

        let online_check = ProofConfig::parse(
            r#"{"repos":{"o/r":{"checkout":"/tmp/r","fetch":false,"checks":{"unit":"true","live":{"command":"true","network":true}}}}}"#,
        )
        .unwrap();
        assert!(online_check.network());

        let online_fetch = ProofConfig::parse(
            r#"{"repos":{"o/r":{"checkout":"/tmp/r","fetch":true,"checks":{"unit":"true"}}}}"#,
        )
        .unwrap();
        assert!(online_fetch.network());

        // Unknown fields and blank commands in detailed check objects fail closed.
        assert!(
            ProofConfig::parse(
                r#"{"repos":{"o/r":{"checkout":"/tmp/r","checks":{"live":{"command":"true","extra":1}}}}}"#,
            )
            .is_err()
        );
        assert!(
            ProofConfig::parse(
                r#"{"repos":{"o/r":{"checkout":"/tmp/r","checks":{"live":{"command":"  ","network":true}}}}}"#,
            )
            .is_err()
        );
    }

    #[test]
    fn proof_and_prepare_preserve_continuation_session_and_valid_provenance() {
        let cfg = ProofConfig::default();
        let make_req = |task: Task, session: &str| Request {
            contract: super::super::super::CONTRACT.into(),
            execution: Some(super::super::super::Execution {
                choice: None,
                context: super::super::super::Context::Continue {
                    session: session.into(),
                },
            }),
            negotiated: None,
            task,
        };

        for task in [
            Task::Prepare {
                repo: REPOSITORY.into(),
                head: "2".repeat(40),
                tree: "1".repeat(40),
                checks: vec!["fixture-pass".into()],
            },
            Task::Proof {
                repo: REPOSITORY.into(),
                head: "2".repeat(40),
                tree: "1".repeat(40),
                checks: vec!["fixture-pass".into()],
            },
        ] {
            let resp = dispatch(&make_req(task.clone(), "cont-proof-1"), &cfg).unwrap();
            assert_eq!(resp.by.session.as_deref(), Some("cont-proof-1"));
            assert!(resp.provenance().expect("v5 provenance").valid());
            assert!(dispatch(&make_req(task, "  "), &cfg).is_err());
        }
    }
}
