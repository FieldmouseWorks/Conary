//! What `cn undo` says it did: the undos it opened or found, one it
//! opened and couldn't record, what trunk already lacks, and the repos
//! whose notes it writes after.

use std::fmt;
use std::path::PathBuf;

use clap::Args;
use serde_json::json;

use conary_core::op::Repo;
use conary_core::{ChangeId, Ledger};
use conary_github::api::Api;
use conary_github::undo::since_green::{self, DEFAULT_MAX_COMMITS, MAX_COMMITS_LIMIT, Outcome};
use conary_github::undo::{How, Undid, Undone, Unrecorded};

use crate::{Cli, Result, choose_tokens};

/// Options specific to stateless `cn undo --since-green`.
#[derive(Args)]
pub(crate) struct SinceGreenArgs {
    /// Statelessly roll back `--repo`'s default branch to its last-known-green
    /// first-parent commit without needing a local ledger or daemon.
    #[arg(long, requires = "repo")]
    pub(crate) since_green: bool,
    /// Default branch to inspect and roll back (defaults to GitHub's default branch).
    #[arg(long, requires = "since_green")]
    pub(crate) default_branch: Option<String>,
    /// Expected red trunk commit SHA; refuses if live trunk moved.
    #[arg(long, requires = "since_green")]
    pub(crate) trunk: Option<String>,
    /// Required check-run or commit-status name that must pass on the target
    /// green commit (repeatable).
    #[arg(long = "check", requires = "since_green")]
    pub(crate) checks: Vec<String>,
    /// GitHub Actions check-run name to ignore (repeatable).
    #[arg(long = "ignore-check", requires = "since_green")]
    pub(crate) ignore_checks: Vec<String>,
    /// Exact commit status context to ignore (repeatable).
    #[arg(long = "ignore-status", requires = "since_green")]
    pub(crate) ignore_statuses: Vec<String>,
    /// Maximum first-parent commits to walk back from trunk (1..=100).
    #[arg(
        long,
        requires = "since_green",
        default_value_t = DEFAULT_MAX_COMMITS,
        value_parser = clap::value_parser!(usize)
    )]
    pub(crate) max_commits: usize,
    /// Compute and print the rollback plan without creating branches or PRs.
    #[arg(long, requires = "since_green")]
    pub(crate) dry_run: bool,
    /// Optional path to write the Markdown rollback summary.
    #[arg(long, requires = "since_green")]
    pub(crate) markdown_out: Option<PathBuf>,
}

/// Refusal error from stateless `cn undo --since-green` (maps to exit 65).
#[derive(Debug)]
pub(crate) struct Refused(pub(crate) String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

pub(crate) fn run_since_green(
    cli: &Cli,
    api_url: &str,
    token_command: Option<&str>,
    repo: &Repo,
    reason: String,
    args: &SinceGreenArgs,
) -> Result<()> {
    if args.max_commits == 0 || args.max_commits > MAX_COMMITS_LIMIT {
        return Err(Refused(format!(
            "--max-commits must be between 1 and {MAX_COMMITS_LIMIT} (got {})",
            args.max_commits
        ))
        .into());
    }
    let tokens = choose_tokens(
        token_command,
        std::env::var("GH_TOKEN").ok().as_deref(),
        std::env::var("GITHUB_TOKEN").ok().as_deref(),
    )?;
    let api = Api::new(api_url, tokens);
    let opts = since_green::Options {
        reason,
        default_branch: args.default_branch.clone(),
        expected_trunk: args.trunk.clone(),
        required_checks: args.checks.clone(),
        ignore_checks: args.ignore_checks.clone(),
        ignore_statuses: args.ignore_statuses.clone(),
        max_commits: args.max_commits,
        dry_run: args.dry_run,
    };

    let outcome = match since_green::run(&api, &api, &api, repo, &opts) {
        Ok(o) => o,
        Err(e) if e.refused() => return Err(Refused(e.to_string()).into()),
        Err(e) => return Err(e.into()),
    };

    if let Some(path) = &args.markdown_out {
        std::fs::write(path, outcome.markdown())?;
    }

    if cli.human {
        print_since_green_human(&outcome);
    } else {
        println!("{}", serde_json::to_string(&outcome)?);
    }
    Ok(())
}

fn print_since_green_human(outcome: &Outcome) {
    match outcome {
        Outcome::AlreadyGreen {
            repo,
            branch,
            trunk,
        } => println!(
            "{repo} {branch} ({}) is already green",
            &trunk[..trunk.len().min(12)]
        ),
        Outcome::DryRun {
            repo,
            default_branch,
            trunk,
            green,
            rollback_branch,
            commits,
            ..
        } => println!(
            "dry-run {repo} {default_branch}: would revert {} -> {} ({} commit(s)) on {rollback_branch}",
            &trunk[..trunk.len().min(12)],
            &green[..green.len().min(12)],
            commits.len()
        ),
        Outcome::Opened {
            url,
            green,
            conflicts,
            ..
        } => {
            let note = if *conflicts {
                "opened (conflict handoff required)"
            } else {
                "opened"
            };
            println!(
                "{url}: reverts to {}, {note}",
                &green[..green.len().min(12)]
            );
        }
        Outcome::Existing { url, green, .. } => {
            println!(
                "{url}: reverts to {}, open already",
                &green[..green.len().min(12)]
            );
        }
        Outcome::AlreadyAttempted {
            url, merged, green, ..
        } => {
            let state = if *merged { "merged" } else { "closed" };
            println!(
                "{url}: reverts to {}, already {state}",
                &green[..green.len().min(12)]
            );
        }
    }
}

pub(crate) fn print_undone(cli: &Cli, got: &Undone, ledger: &Ledger) {
    let u = ledger.change(got.change).expect("undo recorded it");
    let reverts: Vec<String> = got.reverts.iter().map(|id| id.to_string()).collect();
    if cli.human {
        let how = match got.how {
            How::Opened { conflicts: false } => "opened",
            How::Opened { conflicts: true } => {
                "opened, conflicting with trunk: what came after builds on it"
            }
            How::Found => "open already",
        };
        println!("{}: reverts {}, {how}", u.url(), reverts.join(", "));
        if !got.left.is_empty() {
            let left: Vec<String> = got.left.iter().map(|id| id.to_string()).collect();
            println!(
                "  left out, conflicting with the others: {}",
                left.join(", ")
            );
        }
        return;
    }
    let (opened, conflicts) = match got.how {
        How::Opened { conflicts } => (true, Some(conflicts)),
        How::Found => (false, None),
    };
    println!(
        "{}",
        json!({"change": u.id.to_string(), "pr": u.pr, "url": u.url(), "reverts": reverts,
               "left": got.left.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
               "opened": opened, "conflicts": conflicts, "recorded": got.recorded})
    );
}

/// The repos an undo writes the notes of: those of what it found or
/// opened, and of what was asked, that the ledger keeps. One it keeps
/// nothing of has no notes, and isn't asked about.
pub(crate) fn noted(
    ledger: &Ledger,
    done: &Undid,
    change: Option<ChangeId>,
    repo: Option<&Repo>,
) -> Vec<Repo> {
    let mut repos: Vec<Repo> = done
        .undos
        .iter()
        .map(|u| u.change)
        .chain(change)
        .filter_map(|id| ledger.change(id).map(|c| c.repo.clone()))
        .chain(repo.cloned())
        .filter(|r| ledger.changes().any(|c| &c.repo == r))
        .collect();
    repos.sort();
    repos.dedup();
    repos
}

pub(crate) fn print_unrecorded(cli: &Cli, u: &Unrecorded) {
    if cli.human {
        println!(
            "{}: opened, and stopped before it was recorded: run it again to record it",
            u.url()
        );
    } else {
        println!("{}", json!({"unrecorded": u.url(), "pr": u.pr}));
    }
}

pub(crate) fn print_gone(cli: &Cli, gone: &[ChangeId]) {
    if gone.is_empty() {
        return;
    }
    let gone: Vec<String> = gone.iter().map(ChangeId::to_string).collect();
    if cli.human {
        println!(
            "trunk already lacks what these brought: {}",
            gone.join(", ")
        );
    } else {
        println!("{}", json!({"gone": gone}));
    }
}
