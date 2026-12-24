//! Stateless PR merge gate CLI (`cn gate`): evaluates a PR without a local
//! ledger or anchor repository, exiting `0` when mergeable (`allow-auto` or
//! `allow-approved`), `65` when blocked or awaiting human approval, and `75`
//! when GitHub is unavailable.

use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;

use conary_core::Policy;
use conary_core::op::Repo;
use conary_github::attest::Trust;
use conary_github::{Api, gate};

use crate::{Cli, Result, choose_tokens, trust};

/// Default in-repo policy path read from the repository's default branch.
const IN_REPO_POLICY: &str = ".conary/policy.json";

#[derive(Args)]
pub(crate) struct GateArgs {
    /// The repository, as owner/name.
    repo: Repo,
    /// The PR's number.
    pr: u64,
    /// Require the PR's head SHA to match this commit.
    #[arg(long)]
    head: Option<String>,
    /// Class policy JSON file. When omitted, reads `.conary/policy.json` from
    /// `--repo-dir`'s default branch (or uses the built-in default policy).
    #[arg(long, env = "CONARY_POLICY")]
    policy: Option<PathBuf>,
    /// Local git checkout used to read `<default-branch>:.conary/policy.json`
    /// from git objects without executing candidate files.
    #[arg(long)]
    repo_dir: Option<PathBuf>,
    /// Default branch name when reading `.conary/policy.json` from `--repo-dir`.
    #[arg(long, default_value = "main")]
    default_branch: String,
    /// Do not require an attested negative run (not recommended).
    #[arg(long)]
    no_negative: bool,
    /// Check run or status names to ignore when inspecting failing/pending
    /// checks (repeatable, e.g. `--ignore-check conary/gate`).
    #[arg(long = "ignore-check")]
    ignore_checks: Vec<String>,
    /// Render a Markdown summary table instead of JSON.
    #[arg(long)]
    markdown: bool,
    /// The GitHub API's root.
    #[arg(long, env = "GITHUB_API_URL", default_value = "https://api.github.com")]
    api: String,
    /// Command that prints a GitHub token for OWNER/NAME (falls back to
    /// GH_TOKEN / GITHUB_TOKEN).
    #[arg(long, env = "CONARY_TOKEN_COMMAND", hide_env_values = true)]
    token_command: Option<String>,
    #[command(flatten)]
    trust: trust::TrustArgs,
}

/// Sentinel error carrying exit status 65 when `cn gate` refuses a PR.
#[derive(Debug)]
pub(crate) struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

pub(crate) fn run(cli: &Cli, args: &GateArgs) -> Result<()> {
    let policy = load_policy(
        args.policy.as_deref(),
        args.repo_dir.as_deref(),
        &args.default_branch,
    )?;
    let trust = trust::build_trust(&args.trust)?.unwrap_or(Trust {
        signers: Vec::new(),
        fresh: None,
        producers: Default::default(),
    });
    let tokens = choose_tokens(
        args.token_command.as_deref(),
        std::env::var("GH_TOKEN").ok().as_deref(),
        std::env::var("GITHUB_TOKEN").ok().as_deref(),
    )?;
    let api = Api::new(&args.api, tokens);
    let options = gate::Options {
        expected_head: args.head.clone(),
        require_negative: !args.no_negative,
        ignore_checks: args.ignore_checks.clone(),
    };

    let decision = match gate::evaluate(&api, &api, &policy, &trust, &args.repo, args.pr, &options)
    {
        Ok(d) => d,
        Err(gate::GateError::Moved {
            pr,
            expected,
            actual,
        }) => {
            return Err(Refused(format!("#{pr}'s head moved from {expected} to {actual}")).into());
        }
        Err(e) => return Err(e.into()),
    };

    if args.markdown {
        print!("{}", decision.markdown());
    } else if cli.human {
        println!(
            "{}#{} {} {} (head {})",
            decision.repo,
            decision.pr,
            decision.classified.class,
            decision.verdict.as_str(),
            &decision.head[..decision.head.len().min(12)]
        );
        for reason in &decision.reasons {
            println!("  - {reason}");
        }
    } else {
        println!("{}", serde_json::to_string(&decision)?);
    }

    if decision.verdict.allows_merge() {
        Ok(())
    } else {
        Err(Refused(format!(
            "gate {}: {}",
            decision.verdict.as_str(),
            if decision.reasons.is_empty() {
                "refused".to_owned()
            } else {
                decision.reasons.join("; ")
            }
        ))
        .into())
    }
}

/// Load policy from `--policy`, or from `origin/<default-branch>:.conary/policy.json`
/// in `--repo-dir` (git objects only), or fall back to the built-in default
/// policy (`{}`) which still enforces `ALWAYS_R2`.
fn load_policy(
    explicit: Option<&Path>,
    repo_dir: Option<&Path>,
    default_branch: &str,
) -> Result<Policy> {
    if let Some(path) = explicit {
        return Ok(Policy::load(path)?);
    }
    if let Some(dir) = repo_dir {
        let trusted_ref = format!("refs/remotes/origin/{default_branch}");
        let check = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["check-ref-format", &trusted_ref])
            .output()?;
        if !check.status.success() {
            return Err(format!("invalid default branch name: {default_branch:?}").into());
        }
        let verify_ref = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{trusted_ref}^{{commit}}"),
            ])
            .output()?;
        if !verify_ref.status.success() {
            return Err(format!(
                "default branch ref {trusted_ref} not found in {} (fetch origin/{default_branch} first)",
                dir.display()
            )
            .into());
        }
        let spec = format!("{trusted_ref}:{IN_REPO_POLICY}");
        let exists = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["cat-file", "-e", &spec])
            .output()?;
        if exists.status.success() {
            let blob = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["cat-file", "blob", &spec])
                .output()?;
            if !blob.status.success() {
                return Err(format!(
                    "could not read {spec}: {}",
                    String::from_utf8_lossy(&blob.stderr)
                )
                .into());
            }
            return Ok(Policy::parse(&blob.stdout)?);
        }
    }
    Ok(Policy::parse(b"{}")?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use conary_core::policy::{Class, Paths, Touched};

    fn git(repo: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn commit(repo: &Path) {
        git(repo, &["add", "-A"]);
        git(
            repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "c",
            ],
        );
    }

    #[test]
    fn load_policy_reads_default_branch_blob_and_fails_closed_on_missing_ref_or_bad_json() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "-q"]);
        std::fs::write(repo.join("README.md"), "hi\n").unwrap();
        commit(repo);

        // Missing refs/remotes/origin/main must fail closed rather than silently
        // falling back to `{}` and dropping custom R2 rules.
        assert!(load_policy(None, Some(repo), "main").is_err());

        // Fetch HEAD to refs/remotes/origin/main without `.conary/policy.json`:
        // falls back cleanly to default policy with ALWAYS_R2 floor.
        git(repo, &["fetch", ".", "HEAD:refs/remotes/origin/main"]);
        let fallback = load_policy(None, Some(repo), "main").unwrap();
        let gh = fallback.classify(
            &"o/r".parse().unwrap(),
            &Paths {
                files: vec![Touched {
                    path: ".github/workflows/ci.yml".into(),
                    from: None,
                }],
                cut: false,
            },
        );
        assert_eq!(gh.class, Class::R2);

        // Add `.conary/policy.json` on default branch and verify it is loaded
        // from origin/main (ignoring uncommitted/PR edits in the working tree).
        std::fs::create_dir_all(repo.join(".conary")).unwrap();
        std::fs::write(
            repo.join(".conary/policy.json"),
            r#"{"r2": ["^migrations/"], "live": true}"#,
        )
        .unwrap();
        commit(repo);
        git(repo, &["fetch", ".", "HEAD:refs/remotes/origin/main"]);
        // Candidate working tree tries to remove `migrations/` from r2.
        std::fs::write(repo.join(".conary/policy.json"), r#"{}"#).unwrap();

        let trusted = load_policy(None, Some(repo), "main").unwrap();
        let mig = trusted.classify(
            &"o/r".parse().unwrap(),
            &Paths {
                files: vec![Touched {
                    path: "migrations/001.sql".into(),
                    from: None,
                }],
                cut: false,
            },
        );
        assert_eq!(mig.class, Class::R2);

        // Malformed `.conary/policy.json` on origin/main must fail closed.
        std::fs::write(repo.join(".conary/policy.json"), "not json").unwrap();
        commit(repo);
        git(repo, &["fetch", ".", "HEAD:refs/remotes/origin/main"]);
        assert!(load_policy(None, Some(repo), "main").is_err());
    }
}
