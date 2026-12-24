//! [`Source`]: the read-only GitHub calls ingest needs, and the shapes of
//! the answers they share with conary-github's REST client and the
//! simulator.

use conary_core::policy::{Paths, Touched};
use serde::Deserialize;

use super::{
    Annotation, ApiError, CheckRun, Comment, Commit, Event, History, Parent, PullRequest, Review,
    Status,
};

/// A comparison of two commits, as GitHub's compare endpoint answers: their
/// merge base, and the files the later changes.
#[derive(Debug, Deserialize)]
pub struct Comparison {
    pub merge_base_commit: Parent,
    #[serde(default)]
    pub files: Option<Vec<ComparedFile>>,
}

/// One file a comparison changes, and where it started if it was renamed
/// or copied.
#[derive(Debug, Deserialize)]
pub struct ComparedFile {
    filename: String,
    previous_filename: Option<String>,
}

/// The most files GitHub lists for a comparison. It says nothing of the
/// rest, so a list this long may be cut short.
pub const COMPARED_FILES: usize = 300;

/// Which of a repo's PRs to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pulls {
    /// Every one, all states, oldest first.
    All,
    /// The open ones.
    Open,
    /// The hundred closed most recently updated, newest first.
    RecentlyClosed,
}

/// Where ingest reads GitHub from.
pub trait Source {
    fn diff(&self, repo: &str, base: &str, head: &str) -> Result<String, ApiError>;
    fn comments(&self, repo: &str, pr: u64) -> Result<Vec<Comment>, ApiError>;
    fn compare_commits(&self, repo: &str, base: &str, head: &str) -> Result<History, ApiError>;
    fn pull(&self, repo: &str, number: u64) -> Result<PullRequest, ApiError>;
    fn pulls(&self, repo: &str, which: Pulls) -> Result<Vec<PullRequest>, ApiError>;
    fn check_runs(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>, ApiError>;
    /// What GitHub noted on check run `run`.
    fn annotations(&self, repo: &str, run: u64) -> Result<Vec<Annotation>, ApiError>;
    fn statuses(&self, repo: &str, sha: &str) -> Result<Vec<Status>, ApiError>;
    fn reviews(&self, repo: &str, number: u64) -> Result<Vec<Review>, ApiError>;
    fn commit(&self, repo: &str, sha: &str) -> Result<Commit, ApiError>;
    /// The PRs GitHub links a commit to: the one whose merge, squash or
    /// rebase made it, for a commit on trunk.
    fn commit_pulls(&self, repo: &str, sha: &str) -> Result<Vec<u64>, ApiError>;
    /// What happened to the PR, oldest first.
    fn timeline(&self, repo: &str, number: u64) -> Result<Vec<Event>, ApiError>;
    /// The best common ancestor of two commits.
    fn merge_base(&self, repo: &str, a: &str, b: &str) -> Result<String, ApiError>;
    /// The files `head` changes from `base`, an ancestor of it, renames and
    /// copies with where they started.
    fn files(&self, repo: &str, base: &str, head: &str) -> Result<Paths, ApiError>;
}

/// The paths `files` touch, cut when GitHub listed as many as it lists.
pub fn compared(files: Vec<ComparedFile>) -> Paths {
    Paths {
        cut: files.len() >= COMPARED_FILES,
        files: files
            .into_iter()
            .map(|f| Touched {
                path: f.filename,
                from: f.previous_filename,
            })
            .collect(),
    }
}
