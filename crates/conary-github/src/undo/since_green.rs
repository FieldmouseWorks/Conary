//! Stateless red-trunk rollback (`cn undo --since-green`): walks first-parent
//! history on a repository's default branch via GitHub's REST API, locates the
//! most recent commit whose CI checks are green, builds a forward revert commit
//! restoring that exact tree on top of the red trunk (without rewriting
//! history), updates it against live trunk if trunk moved concurrently
//! (flagging conflicts for handoff), and opens an idempotent rollback PR.
//!
//! Needs no daemon, local ledger, or anchor repository.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use conary_core::op::{Repo, undo_reason};
use serde::{Deserialize, Serialize};

use crate::api::{ApiError, CheckRun, Source, Status};
use crate::branches::{BRANCHES, Branches, Merged};
use crate::undo::Reverts;

/// Prefix for branches owned by stateless red-trunk rollbacks.
pub const UNDO_GREEN_PREFIX: &str = "conary/undo-green/";

/// HTML comment prefix embedding machine-readable rollback metadata in the PR body.
const MARKER_PREFIX: &str = "<!-- conary-undo-green: ";

/// Commit message trailer marking a rollback commit for loop protection.
const TRAILER_PREFIX: &str = "Conary-Undo-Green:";

/// Default maximum number of first-parent commits walked when searching for
/// the last green trunk commit.
pub const DEFAULT_MAX_COMMITS: usize = 20;

/// Hard upper bound on first-parent commits walked in one invocation.
pub const MAX_COMMITS_LIMIT: usize = 100;

/// Options controlling stateless red-trunk rollback.
#[derive(Debug, Clone)]
pub struct Options {
    /// Nonblank operational reason (recorded in the PR body and commit message).
    pub reason: String,
    /// Optional explicit default branch name; defaults to GitHub's default branch.
    pub default_branch: Option<String>,
    /// Optional expected red trunk commit SHA; refuses if live trunk moved.
    pub expected_trunk: Option<String>,
    /// Optional required check-run or commit-status names that must pass on the
    /// target green commit. When empty, all non-ignored checks must be passing
    /// (with at least one affirmative pass).
    pub required_checks: Vec<String>,
    /// GitHub Actions check-run names to ignore when classifying commit health
    /// (strictly scoped to `github-actions`, matching `gate`).
    pub ignore_checks: Vec<String>,
    /// Exact commit status contexts to ignore when classifying commit health.
    pub ignore_statuses: Vec<String>,
    /// Maximum first-parent commits to walk back from trunk (1..=100).
    pub max_commits: usize,
    /// Plan the rollback without creating branches or opening a PR.
    pub dry_run: bool,
}

impl Options {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            default_branch: None,
            expected_trunk: None,
            required_checks: Vec::new(),
            ignore_checks: Vec::new(),
            ignore_statuses: Vec::new(),
            max_commits: DEFAULT_MAX_COMMITS,
            dry_run: false,
        }
    }
}

/// One commit landed on trunk after the last-known-green commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CulpritCommit {
    pub sha: String,
    pub subject: String,
    pub prs: Vec<u64>,
}

/// Machine-readable outcome of `since_green::run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum Outcome {
    /// Default branch tip is already green; no rollback needed.
    AlreadyGreen {
        repo: String,
        branch: String,
        trunk: String,
    },
    /// `--dry-run`: rollback plan computed without writing to GitHub.
    DryRun {
        repo: String,
        default_branch: String,
        trunk: String,
        green: String,
        green_tree: String,
        rollback_branch: String,
        failures: Vec<String>,
        commits: Vec<CulpritCommit>,
        prs: Vec<u64>,
    },
    /// Opened a new rollback PR restoring `green_tree`.
    Opened {
        repo: String,
        default_branch: String,
        pr: u64,
        url: String,
        rollback_branch: String,
        commit: String,
        trunk: String,
        green: String,
        green_tree: String,
        failures: Vec<String>,
        commits: Vec<CulpritCommit>,
        prs: Vec<u64>,
        conflicts: bool,
    },
    /// An open rollback PR already exists for `(trunk, green)`.
    Existing {
        repo: String,
        default_branch: String,
        pr: u64,
        url: String,
        rollback_branch: String,
        trunk: String,
        green: String,
        green_tree: String,
        commits: Vec<CulpritCommit>,
        prs: Vec<u64>,
    },
    /// A rollback PR for `(trunk, green)` was already closed or merged;
    /// refusing to open a duplicate automatically.
    AlreadyAttempted {
        repo: String,
        default_branch: String,
        pr: u64,
        url: String,
        rollback_branch: String,
        merged: bool,
        trunk: String,
        green: String,
        green_tree: String,
        commits: Vec<CulpritCommit>,
        prs: Vec<u64>,
    },
}

impl Outcome {
    /// Render a concise Markdown summary suitable for GitHub Actions job summaries.
    pub fn markdown(&self) -> String {
        match self {
            Self::AlreadyGreen {
                repo,
                branch,
                trunk,
            } => format!(
                "### Conary Auto-Undo — Already Green\n\n`{repo}` `{branch}` (`{}`) is already green; no rollback needed.\n",
                short(trunk)
            ),
            Self::DryRun {
                repo,
                default_branch,
                trunk,
                green,
                green_tree,
                rollback_branch,
                failures,
                commits,
                prs,
            } => {
                let mut out = String::new();
                out.push_str("### Conary Auto-Undo — Dry Run\n\n");
                out.push_str(&format!(
                    "- **Repo:** `{repo}` (`{default_branch}`)\n- **Red trunk:** `{}`\n- **Last green:** `{}` (tree `{}`)\n- **Planned branch:** `{rollback_branch}`\n",
                    short(trunk),
                    short(green),
                    short(green_tree)
                ));
                append_details(&mut out, failures, commits, prs);
                out
            }
            Self::Opened {
                repo,
                default_branch,
                pr,
                url,
                rollback_branch,
                commit: _,
                trunk,
                green,
                green_tree,
                failures,
                commits,
                prs,
                conflicts,
            } => {
                let mut out = String::new();
                if *conflicts {
                    out.push_str(&format!(
                        "### Conary Auto-Undo — Opened PR #{pr} (Conflict Handoff Required)\n\n"
                    ));
                } else {
                    out.push_str(&format!("### Conary Auto-Undo — Opened PR #{pr}\n\n"));
                }
                out.push_str(&format!(
                    "- **PR:** {url}\n- **Repo:** `{repo}` (`{default_branch}`)\n- **Branch:** `{rollback_branch}`\n- **Red trunk:** `{}`\n- **Last green:** `{}` (tree `{}`)\n- **Conflicts with live trunk:** `{conflicts}`\n",
                    short(trunk),
                    short(green),
                    short(green_tree)
                ));
                append_details(&mut out, failures, commits, prs);
                out
            }
            Self::Existing {
                pr,
                url,
                trunk,
                green,
                ..
            } => format!(
                "### Conary Auto-Undo — Existing PR #{pr}\n\nRollback PR {url} is already open for `{}` -> `{}`.\n",
                short(trunk),
                short(green)
            ),
            Self::AlreadyAttempted {
                pr,
                url,
                merged,
                trunk,
                green,
                ..
            } => format!(
                "### Conary Auto-Undo — Already Attempted (PR #{pr})\n\nRollback PR {url} for `{}` -> `{}` is already {}; skipping duplicate rollback.\n",
                short(trunk),
                short(green),
                if *merged { "merged" } else { "closed" }
            ),
        }
    }
}

/// Refusal or transport error returned by `since_green::run`.
#[derive(Debug)]
pub enum SinceGreenError {
    Api(ApiError),
    InvalidOptions(String),
    MissingDefaultBranch(String),
    Moved { expected: String, actual: String },
    NotRed { trunk: String },
    AlreadyRollback { trunk: String },
    NoGreenFound { trunk: String, scanned: usize },
    NoTreeChange { trunk: String, green: String },
    BranchConflict { branch: String },
}

impl SinceGreenError {
    /// Whether this error is a clean refusal before writing (exit 65) rather
    /// than a transient GitHub or unexpected runtime error.
    pub fn refused(&self) -> bool {
        !matches!(self, Self::Api(_))
    }
}

impl fmt::Display for SinceGreenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api(e) => write!(f, "{e}"),
            Self::InvalidOptions(msg) => write!(f, "{msg}"),
            Self::MissingDefaultBranch(b) => write!(f, "default branch `{b}` not found on GitHub"),
            Self::Moved { expected, actual } => write!(
                f,
                "trunk moved from {} to {} before rollback",
                short(expected),
                short(actual)
            ),
            Self::NotRed { trunk } => write!(
                f,
                "trunk {} is not red (checks are pending or absent); refusing to roll back",
                short(trunk)
            ),
            Self::AlreadyRollback { trunk } => write!(
                f,
                "trunk {} is already a Conary auto-undo rollback commit; refusing recursive rollback",
                short(trunk)
            ),
            Self::NoGreenFound { trunk, scanned } => write!(
                f,
                "no green first-parent commit found within {scanned} commit(s) behind red trunk {}",
                short(trunk)
            ),
            Self::NoTreeChange { trunk, green } => write!(
                f,
                "red trunk {} already has the exact same tree as last green commit {}; rollback would be a no-op",
                short(trunk),
                short(green)
            ),
            Self::BranchConflict { branch } => write!(
                f,
                "rollback branch `{branch}` already exists with unexpected commit history; refusing to overwrite"
            ),
        }
    }
}

impl std::error::Error for SinceGreenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Api(e) => Some(e),
            _ => None,
        }
    }
}

impl From<ApiError> for SinceGreenError {
    fn from(e: ApiError) -> Self {
        Self::Api(e)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RollbackMarker {
    trunk: String,
    green: String,
    green_tree: String,
    commits: Vec<String>,
    prs: Vec<u64>,
    conflicts: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CommitHealth {
    Green,
    Red(Vec<String>),
    Pending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SuiteKey {
    Suite(u64),
    Run(u64),
}

/// Execute stateless red-trunk rollback on `repo`.
pub fn run<S, B, R>(
    source: &S,
    branches: &B,
    reverts: &R,
    repo: &Repo,
    opts: &Options,
) -> Result<Outcome, SinceGreenError>
where
    S: Source + ?Sized,
    B: Branches + ?Sized,
    R: Reverts + ?Sized,
{
    let reason =
        undo_reason(&opts.reason).map_err(|e| SinceGreenError::InvalidOptions(e.to_owned()))?;
    if opts.max_commits == 0 || opts.max_commits > MAX_COMMITS_LIMIT {
        return Err(SinceGreenError::InvalidOptions(format!(
            "max_commits must be between 1 and {MAX_COMMITS_LIMIT} (got {})",
            opts.max_commits
        )));
    }
    if let Some(expected) = &opts.expected_trunk
        && !is_valid_oid(expected)
    {
        return Err(SinceGreenError::InvalidOptions(format!(
            "invalid expected trunk commit SHA: `{expected}`"
        )));
    }

    let repo_owned = repo.to_string();
    let repo_str = repo_owned.as_str();
    let default_branch = match &opts.default_branch {
        Some(b) if !b.trim().is_empty() => b.trim().to_owned(),
        Some(_) => {
            return Err(SinceGreenError::InvalidOptions(
                "default_branch must not be blank".into(),
            ));
        }
        None => branches.default_branch(repo_str)?,
    };

    let trunk_head = branches
        .branch(repo_str, &default_branch)?
        .ok_or_else(|| SinceGreenError::MissingDefaultBranch(default_branch.clone()))?;
    if !is_valid_oid(&trunk_head) {
        return Err(SinceGreenError::InvalidOptions(format!(
            "GitHub returned invalid trunk OID: `{trunk_head}`"
        )));
    }
    if let Some(expected) = &opts.expected_trunk
        && expected != &trunk_head
    {
        return Err(SinceGreenError::Moved {
            expected: expected.clone(),
            actual: trunk_head,
        });
    }

    let failures = match classify_commit(source, repo_str, &trunk_head, opts)? {
        CommitHealth::Green => {
            return Ok(Outcome::AlreadyGreen {
                repo: repo_str.to_owned(),
                branch: default_branch,
                trunk: trunk_head,
            });
        }
        CommitHealth::Pending => return Err(SinceGreenError::NotRed { trunk: trunk_head }),
        CommitHealth::Red(f) => f,
    };

    // Walk first-parent commits from `trunk_head` until we find the most
    // recent green commit (bounded by `opts.max_commits`).
    let mut visited = BTreeSet::new();
    let mut culprits: Vec<CulpritCommit> = Vec::new();
    let mut current_sha = trunk_head.clone();
    let mut green_sha: Option<String> = None;

    for step in 0..=opts.max_commits {
        if !visited.insert(current_sha.clone()) {
            return Err(SinceGreenError::InvalidOptions(format!(
                "cycle detected in commit history at `{current_sha}`"
            )));
        }
        let commit = source.commit(repo_str, &current_sha)?;
        if step == 0 && is_rollback_commit(source, repo_str, &trunk_head, &commit)? {
            return Err(SinceGreenError::AlreadyRollback { trunk: trunk_head });
        }

        if step > 0
            && matches!(
                classify_commit(source, repo_str, &current_sha, opts)?,
                CommitHealth::Green
            )
        {
            green_sha = Some(current_sha);
            break;
        }

        if step == opts.max_commits {
            break;
        }

        let mut prs = source.commit_pulls(repo_str, &current_sha)?;
        prs.sort_unstable();
        prs.dedup();
        let subject = commit
            .commit
            .as_ref()
            .and_then(|d| d.message.as_deref())
            .map(first_line)
            .unwrap_or_default();
        culprits.push(CulpritCommit {
            sha: current_sha.clone(),
            subject,
            prs,
        });

        let Some(parent) = commit.parents.first() else {
            break;
        };
        if !is_valid_oid(&parent.sha) {
            return Err(SinceGreenError::InvalidOptions(format!(
                "invalid parent OID `{}` on commit `{current_sha}`",
                parent.sha
            )));
        }
        current_sha = parent.sha.clone();
    }

    let Some(green_sha) = green_sha else {
        return Err(SinceGreenError::NoGreenFound {
            trunk: trunk_head,
            scanned: culprits.len(),
        });
    };

    let trunk_tree = branches.tree(repo_str, &trunk_head)?;
    let green_tree = branches.tree(repo_str, &green_sha)?;
    if !is_valid_oid(&trunk_tree) || !is_valid_oid(&green_tree) {
        return Err(SinceGreenError::InvalidOptions(
            "GitHub returned invalid tree OID".into(),
        ));
    }
    if trunk_tree == green_tree {
        return Err(SinceGreenError::NoTreeChange {
            trunk: trunk_head,
            green: green_sha,
        });
    }

    let all_prs: Vec<u64> = culprits
        .iter()
        .flat_map(|c| c.prs.iter().copied())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let rollback_branch = rollback_branch_name(&trunk_head, &green_sha);

    if opts.dry_run {
        return Ok(Outcome::DryRun {
            repo: repo_str.to_owned(),
            default_branch,
            trunk: trunk_head,
            green: green_sha,
            green_tree,
            rollback_branch,
            failures,
            commits: culprits,
            prs: all_prs,
        });
    }

    // Idempotency & human-dismissal guard: check existing PRs from this exact
    // rollback branch targeting `default_branch`.
    let existing_prs = reverts.pulls_from(repo_str, &rollback_branch)?;
    let mut closed_attempt: Option<(u64, String, bool)> = None;
    for num in existing_prs {
        let pr = source.pull(repo_str, num)?;
        if pr.base.name != default_branch {
            continue;
        }
        let url = pr_url(repo_str, num);
        if pr.state == "open" {
            return Ok(Outcome::Existing {
                repo: repo_str.to_owned(),
                default_branch,
                pr: num,
                url,
                rollback_branch,
                trunk: trunk_head,
                green: green_sha,
                green_tree,
                commits: culprits,
                prs: all_prs,
            });
        }
        closed_attempt = Some((num, url, pr.is_merged()));
    }
    if let Some((pr, url, merged)) = closed_attempt {
        return Ok(Outcome::AlreadyAttempted {
            repo: repo_str.to_owned(),
            default_branch,
            pr,
            url,
            rollback_branch,
            merged,
            trunk: trunk_head,
            green: green_sha,
            green_tree,
            commits: culprits,
            prs: all_prs,
        });
    }

    // Build or recover the rollback branch restoring `green_tree` on `trunk_head`.
    let commit_msg = build_commit_message(
        &default_branch,
        &trunk_head,
        &green_sha,
        &reason,
        &culprits,
        &all_prs,
    );
    let mut commit_sha = match branches.branch(repo_str, &rollback_branch)? {
        Some(existing_sha) => {
            verify_recoverable_branch(
                source,
                branches,
                repo_str,
                &rollback_branch,
                &existing_sha,
                &trunk_head,
                &green_tree,
            )?;
            existing_sha
        }
        None => {
            let sha = reverts.make_commit(repo_str, &green_tree, &trunk_head, &commit_msg)?;
            branches.create_branch(repo_str, &rollback_branch, &sha)?;
            sha
        }
    };

    // If trunk moved while we created the rollback commit, merge live trunk
    // into our rollback branch and surface any merge conflict for handoff.
    let mut conflicts = false;
    let live_trunk = branches
        .branch(repo_str, &default_branch)?
        .ok_or_else(|| SinceGreenError::MissingDefaultBranch(default_branch.clone()))?;
    if live_trunk != trunk_head {
        match branches.merge(
            repo_str,
            &rollback_branch,
            &live_trunk,
            &format!("Merge {default_branch} into {rollback_branch}"),
        )? {
            Merged::Commit { sha, .. } => commit_sha = sha,
            Merged::Already => {}
            Merged::Conflict => conflicts = true,
        }
    }

    let title = format!(
        "undo: revert {default_branch} to {} after red CI",
        short(&green_sha)
    );
    let body = build_pr_body(
        &reason,
        &default_branch,
        &trunk_head,
        &green_sha,
        &green_tree,
        &failures,
        &culprits,
        &all_prs,
        conflicts,
    );
    let pr = reverts.open_pull(repo_str, &rollback_branch, &default_branch, &title, &body)?;
    let url = pr_url(repo_str, pr);

    Ok(Outcome::Opened {
        repo: repo_str.to_owned(),
        default_branch,
        pr,
        url,
        rollback_branch,
        commit: commit_sha,
        trunk: trunk_head,
        green: green_sha,
        green_tree,
        failures,
        commits: culprits,
        prs: all_prs,
        conflicts,
    })
}

/// Deterministic repo-owned branch name for a `(trunk, green)` rollback.
pub fn rollback_branch_name(trunk: &str, green: &str) -> String {
    debug_assert!(UNDO_GREEN_PREFIX.starts_with(BRANCHES));
    format!("{UNDO_GREEN_PREFIX}{}-{}", short(trunk), short(green))
}

fn verify_recoverable_branch<S, B>(
    source: &S,
    branches: &B,
    repo: &str,
    branch: &str,
    existing_sha: &str,
    trunk_head: &str,
    green_tree: &str,
) -> Result<(), SinceGreenError>
where
    S: Source + ?Sized,
    B: Branches + ?Sized,
{
    let commit = source.commit(repo, existing_sha)?;
    let tree = branches.tree(repo, existing_sha)?;
    let first_parent = commit.parents.first().map(|p| p.sha.as_str());
    if tree == green_tree && first_parent == Some(trunk_head) {
        return Ok(());
    }
    if commit.parents.len() == 2
        && let Some(p0) = first_parent
    {
        let p0_commit = source.commit(repo, p0)?;
        let p0_tree = branches.tree(repo, p0)?;
        if p0_tree == green_tree
            && p0_commit.parents.first().map(|p| p.sha.as_str()) == Some(trunk_head)
        {
            return Ok(());
        }
    }
    Err(SinceGreenError::BranchConflict {
        branch: branch.to_owned(),
    })
}

fn is_rollback_commit<S: Source + ?Sized>(
    source: &S,
    repo: &str,
    sha: &str,
    commit: &crate::api::Commit,
) -> Result<bool, SinceGreenError> {
    if let Some(msg) = commit.commit.as_ref().and_then(|d| d.message.as_deref())
        && msg.lines().any(|line| {
            let trimmed = line.trim();
            trimmed.len() >= TRAILER_PREFIX.len()
                && trimmed[..TRAILER_PREFIX.len()].eq_ignore_ascii_case(TRAILER_PREFIX)
        })
    {
        return Ok(true);
    }
    for pr_num in source.commit_pulls(repo, sha)? {
        let pr = source.pull(repo, pr_num)?;
        let same_repo = pr
            .head
            .repo
            .as_ref()
            .and_then(|r| r.full_name.as_deref())
            .is_some_and(|name| name.eq_ignore_ascii_case(repo));
        if pr.is_merged() && same_repo && pr.head.name.starts_with(UNDO_GREEN_PREFIX) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn classify_commit<S: Source + ?Sized>(
    source: &S,
    repo: &str,
    sha: &str,
    opts: &Options,
) -> Result<CommitHealth, SinceGreenError> {
    let check_runs = source.check_runs(repo, sha)?;
    let statuses = source.statuses(repo, sha)?;

    let ignored_checks: BTreeSet<&str> = opts
        .ignore_checks
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let ignored_statuses: BTreeSet<&str> = opts
        .ignore_statuses
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let required: Vec<&str> = opts
        .required_checks
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    // Select authoritative latest check run per (producer_app_slug, suite_key, name),
    // excluding ignored_checks ONLY when produced by GitHub Actions.
    let mut latest_runs: BTreeMap<(String, SuiteKey, &str), &CheckRun> = BTreeMap::new();
    for run in &check_runs {
        if run.by_actions() && ignored_checks.contains(run.name.as_str()) {
            continue;
        }
        let producer = run
            .app
            .as_ref()
            .map(|a| a.slug.to_lowercase())
            .unwrap_or_default();
        let suite = match run.check_suite.as_ref() {
            Some(s) => SuiteKey::Suite(s.id),
            None => SuiteKey::Run(run.id),
        };
        latest_runs
            .entry((producer, suite, run.name.as_str()))
            .and_modify(|prev| {
                if run.id > prev.id {
                    *prev = run;
                }
            })
            .or_insert(run);
    }

    // Select newest status per exact context, excluding exact ignored_statuses.
    let mut latest_statuses: BTreeMap<&str, &Status> = BTreeMap::new();
    for st in &statuses {
        if ignored_statuses.contains(st.context.as_str()) {
            continue;
        }
        latest_statuses.entry(st.context.as_str()).or_insert(st);
    }

    let mut failures = Vec::new();
    let mut any_pending = false;
    let mut any_pass = false;

    for run in latest_runs.values() {
        if run.status != "completed" {
            any_pending = true;
            continue;
        }
        match run.conclusion.as_deref() {
            Some("success") => any_pass = true,
            Some("neutral" | "skipped") => {}
            other => failures.push(format!("{}: {}", run.name, other.unwrap_or("unknown"))),
        }
    }

    for st in latest_statuses.values() {
        match st.state.as_str() {
            "success" => any_pass = true,
            "pending" => any_pending = true,
            other => failures.push(format!("{}: {other}", st.context)),
        }
    }

    if !failures.is_empty() {
        failures.sort();
        failures.dedup();
        return Ok(CommitHealth::Red(failures));
    }

    if required.is_empty() {
        if any_pending || !any_pass {
            return Ok(CommitHealth::Pending);
        }
        return Ok(CommitHealth::Green);
    }

    // When explicit `--check` names are configured, every required check must
    // be present with zero pending runs/statuses and at least one `success`.
    for req in &required {
        let mut matched_pass = false;
        let mut matched_pending = false;
        let mut matched_any = false;

        for run in latest_runs.values().filter(|r| r.name == *req) {
            matched_any = true;
            if run.status != "completed" {
                matched_pending = true;
            } else if run.conclusion.as_deref() == Some("success") {
                matched_pass = true;
            }
        }
        if let Some(st) = latest_statuses.get(req) {
            matched_any = true;
            if st.state == "pending" {
                matched_pending = true;
            } else if st.state == "success" {
                matched_pass = true;
            }
        }
        if !matched_any || matched_pending || !matched_pass {
            return Ok(CommitHealth::Pending);
        }
    }

    Ok(CommitHealth::Green)
}

fn build_commit_message(
    default_branch: &str,
    trunk: &str,
    green: &str,
    reason: &str,
    commits: &[CulpritCommit],
    prs: &[u64],
) -> String {
    let mut msg = format!(
        "undo: revert {default_branch} to {} after red CI\n\n{reason}\n\n",
        short(green)
    );
    if !prs.is_empty() {
        let pr_list = prs
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        msg.push_str(&format!("Reverted PRs: {pr_list}\n"));
    }
    msg.push_str("Reverted commits (newest first):\n");
    for c in commits {
        if c.subject.is_empty() {
            msg.push_str(&format!("- {}\n", short(&c.sha)));
        } else {
            msg.push_str(&format!("- {} {}\n", short(&c.sha), c.subject));
        }
    }
    msg.push_str(&format!("\n{TRAILER_PREFIX} {trunk} -> {green}\n"));
    msg
}

#[allow(clippy::too_many_arguments)]
fn build_pr_body(
    reason: &str,
    default_branch: &str,
    trunk: &str,
    green: &str,
    green_tree: &str,
    failures: &[String],
    commits: &[CulpritCommit],
    prs: &[u64],
    conflicts: bool,
) -> String {
    let mut body = String::new();
    body.push_str(reason);
    body.push_str("\n\n");
    body.push_str(&format!(
        "| Field | Value |\n|---|---|\n| Branch | `{default_branch}` |\n| Red trunk | `{trunk}` |\n| Last green | `{green}` |\n| Restored tree | `{green_tree}` |\n| Conflicts with live trunk | `{conflicts}` |\n"
    ));
    append_details(&mut body, failures, commits, prs);
    if conflicts {
        body.push_str("\n### Conflict handoff required\n\n");
        body.push_str(
            "Trunk advanced while preparing this rollback and conflicted with restoring the last green tree. Resolve the conflicts on this branch against live trunk (or land a forward fix) and close this PR if superseded.\n",
        );
    }
    let marker = RollbackMarker {
        trunk: trunk.to_owned(),
        green: green.to_owned(),
        green_tree: green_tree.to_owned(),
        commits: commits.iter().map(|c| c.sha.clone()).collect(),
        prs: prs.to_vec(),
        conflicts,
    };
    let json = serde_json::to_string(&marker).expect("rollback marker serializes");
    body.push_str(&format!("\n{MARKER_PREFIX}{json} -->\n"));
    body
}

fn append_details(out: &mut String, failures: &[String], commits: &[CulpritCommit], prs: &[u64]) {
    if !failures.is_empty() {
        out.push_str("\n**Failing checks on red trunk:**\n");
        for f in failures {
            out.push_str(&format!("- `{f}`\n"));
        }
    }
    if !prs.is_empty() {
        let list = prs
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("\n**Reverted PRs:** {list}\n"));
    }
    if !commits.is_empty() {
        out.push_str("\n**Reverted commits (newest first):**\n");
        for c in commits {
            let pr_suffix = if c.prs.is_empty() {
                String::new()
            } else {
                let list = c
                    .prs
                    .iter()
                    .map(|n| format!("#{n}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(" ({list})")
            };
            if c.subject.is_empty() {
                out.push_str(&format!("- `{}`{pr_suffix}\n", short(&c.sha)));
            } else {
                out.push_str(&format!("- `{}` {}{pr_suffix}\n", short(&c.sha), c.subject));
            }
        }
    }
}

fn first_line(message: &str) -> String {
    let line = message.lines().next().unwrap_or("").trim();
    line.chars().take(120).collect()
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

fn pr_url(repo: &str, pr: u64) -> String {
    format!("https://github.com/{repo}/pull/{pr}")
}

fn is_valid_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64)
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
