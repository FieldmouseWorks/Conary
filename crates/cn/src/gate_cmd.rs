//! Stateless PR merge gate CLI (`cn gate`): evaluates a PR without a local
//! ledger or anchor repository, exiting `0` when mergeable (`allow-auto` or
//! `allow-approved`), `65` when blocked or awaiting human approval, `75` when
//! GitHub is unavailable, and `2` on invalid CLI arguments.

use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;

use conary_core::Policy;
use conary_core::op::Repo;
use conary_github::account::Accounts;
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
    /// Explicit class policy JSON file.
    #[arg(long, env = "CONARY_POLICY", conflicts_with = "default_policy")]
    policy: Option<PathBuf>,
    /// Local git checkout used to read `<default-branch>:.conary/policy.json`
    /// from git objects without executing candidate files. Its ref tip is
    /// verified against the evaluated live trunk commit.
    #[arg(long, conflicts_with = "default_policy")]
    repo_dir: Option<PathBuf>,
    /// Explicitly opt into the built-in default policy (`{}` with `ALWAYS_R2`)
    /// when neither `--policy` nor `--repo-dir` is supplied.
    #[arg(long)]
    default_policy: bool,
    /// Default branch name when reading `.conary/policy.json` from `--repo-dir`.
    #[arg(long, default_value = "main")]
    default_branch: String,
    /// Authorized human reviewer accounts (LOGIN:ID, comma-separated) whose
    /// approvals may unlock `R2` or `review` PRs. Without any, `R2`/`review`
    /// fails closed.
    #[arg(long = "approver", env = "CONARY_APPROVERS")]
    approvers: Vec<Accounts>,
    /// Trusted `conary service v1` check names required as passing judgment on
    /// `(merge_commit, candidate_tree)` for `R2` changes.
    #[arg(
        long = "judgment-check",
        env = "CONARY_JUDGMENT_CHECKS",
        value_delimiter = ','
    )]
    judgment_checks: Vec<String>,
    /// Do not require an attested negative run (not recommended).
    #[arg(long)]
    no_negative: bool,
    /// GitHub Actions check-run names to ignore when inspecting failing/pending
    /// checks (repeatable, e.g. `--ignore-check "gate / gate"`).
    #[arg(long = "ignore-check")]
    ignore_checks: Vec<String>,
    /// Commit status contexts to ignore when inspecting failing/pending
    /// statuses (repeatable, e.g. `--ignore-status conary/gate`).
    #[arg(long = "ignore-status")]
    ignore_statuses: Vec<String>,
    /// Render a Markdown summary table instead of JSON on stdout.
    #[arg(long)]
    markdown: bool,
    /// Also write the Markdown summary table to this path (so CI callers can
    /// read JSON on stdout and publish a PR comment / step summary in one call).
    #[arg(long, value_name = "PATH")]
    markdown_out: Option<PathBuf>,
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
    let loaded = load_policy(
        args.policy.as_deref(),
        args.repo_dir.as_deref(),
        args.default_policy,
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
    let authorized_approvers: Accounts = args.approvers.iter().collect();
    let options = gate::Options {
        expected_head: args.head.clone(),
        require_negative: !args.no_negative,
        authorized_approvers,
        judgment_checks: args
            .judgment_checks
            .iter()
            .map(|c| c.trim())
            .filter(|c| !c.is_empty())
            .map(str::to_owned)
            .collect(),
        ignore_checks: args.ignore_checks.clone(),
        ignore_statuses: args.ignore_statuses.clone(),
    };

    let decision = match gate::evaluate(
        &api,
        &api,
        &loaded.policy,
        &trust,
        &args.repo,
        args.pr,
        &options,
    ) {
        Ok(d) => d,
        Err(gate::GateError::Moved {
            pr,
            expected,
            actual,
        }) => {
            return Err(Refused(format!("#{pr} moved from {expected} to {actual}")).into());
        }
        Err(e) => return Err(e.into()),
    };

    // Bind in-repo policy strictly to the evaluated live trunk commit.
    if let Some(policy_commit) = &loaded.commit
        && *policy_commit != decision.trunk
    {
        return Err(Refused(format!(
            "loaded policy from default-branch commit {} but live trunk is {}",
            &policy_commit[..policy_commit.len().min(12)],
            &decision.trunk[..decision.trunk.len().min(12)],
        ))
        .into());
    }

    if let Some(path) = &args.markdown_out {
        std::fs::write(path, decision.markdown())?;
    }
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

struct LoadedPolicy {
    policy: Policy,
    /// When loaded from `--repo-dir`, the exact default-branch commit SHA.
    commit: Option<String>,
}

/// Load policy from `--policy`, from `origin/<default-branch>:.conary/policy.json`
/// in `--repo-dir` (using `git ls-tree` to distinguish confirmed absence from
/// git errors), or from `{}` when `--default-policy` is explicitly passed.
fn load_policy(
    explicit: Option<&Path>,
    repo_dir: Option<&Path>,
    default_policy: bool,
    default_branch: &str,
) -> Result<LoadedPolicy> {
    if let Some(path) = explicit {
        return Ok(LoadedPolicy {
            policy: Policy::load(path)?,
            commit: None,
        });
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
        let commit = String::from_utf8(verify_ref.stdout)?.trim().to_owned();
        let ls = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["ls-tree", "-z", &commit, "--", IN_REPO_POLICY])
            .output()?;
        if !ls.status.success() {
            return Err(format!(
                "failed to inspect {commit}:{IN_REPO_POLICY}: {}",
                String::from_utf8_lossy(&ls.stderr)
            )
            .into());
        }
        if ls.stdout.is_empty() {
            return Ok(LoadedPolicy {
                policy: Policy::parse(b"{}")?,
                commit: Some(commit),
            });
        }
        let spec = format!("{commit}:{IN_REPO_POLICY}");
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
        return Ok(LoadedPolicy {
            policy: Policy::parse(&blob.stdout)?,
            commit: Some(commit),
        });
    }
    if default_policy {
        return Ok(LoadedPolicy {
            policy: Policy::parse(b"{}")?,
            commit: None,
        });
    }
    Err("pass --policy FILE, --repo-dir DIR, or --default-policy explicitly".into())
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
    fn load_policy_requires_source_reads_default_branch_and_fails_closed() {
        // Omitting all of --policy, --repo-dir, and --default-policy must fail closed.
        assert!(load_policy(None, None, false, "main").is_err());
        assert!(load_policy(None, None, true, "main").is_ok());

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "-q"]);
        std::fs::write(repo.join("README.md"), "hi\n").unwrap();
        commit(repo);

        // Missing refs/remotes/origin/main must fail closed rather than silently
        // falling back to `{}` and dropping custom R2 rules.
        assert!(load_policy(None, Some(repo), false, "main").is_err());

        // Fetch HEAD to refs/remotes/origin/main without `.conary/policy.json`:
        // confirmed absence via `git ls-tree` falls back cleanly with commit bound.
        git(repo, &["fetch", ".", "HEAD:refs/remotes/origin/main"]);
        let fallback = load_policy(None, Some(repo), false, "main").unwrap();
        assert!(fallback.commit.is_some());
        let gh = fallback.policy.classify(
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
        std::fs::write(repo.join(".conary/policy.json"), r#"{}"#).unwrap();

        let trusted = load_policy(None, Some(repo), false, "main").unwrap();
        let mig = trusted.policy.classify(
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
        assert!(load_policy(None, Some(repo), false, "main").is_err());
    }
}
