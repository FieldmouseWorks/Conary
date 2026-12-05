//! [`Source`] and its REST implementation on [`Api`]: the read-only GitHub
//! calls ingest needs.

use conary_core::policy::{Paths, Touched};
use serde::Deserialize;

use super::{
    Annotation, Api, ApiError, CheckRun, Comment, Commit, Event, History, PER_PAGE, Page, Parent,
    PullNumber, PullRequest, Review, Status, paged, read, unreachable,
};

#[derive(Debug, Deserialize)]
struct CheckRuns {
    total_count: usize,
    check_runs: Vec<CheckRun>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Comparison {
    merge_base_commit: Parent,
    #[serde(default)]
    pub(crate) files: Vec<ComparedFile>,
}

/// One file a comparison changes, and where it started if it was renamed
/// or copied.
#[derive(Debug, Deserialize)]
pub(crate) struct ComparedFile {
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

impl Source for Api {
    fn diff(&self, repo: &str, base: &str, head: &str) -> Result<String, ApiError> {
        let path = format!("/repos/{repo}/compare/{base}...{head}");
        let url = format!("{}{path}", self.base);
        let mut response = self
            .agent
            .get(&url)
            .header("Authorization", &self.authorization(&path)?)
            .header("Accept", "application/vnd.github.diff")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .call()
            .map_err(|e| unreachable(&url, e))?;
        if !response.status().is_success() {
            return Err(self.failed(&url, &mut response));
        }
        String::from_utf8(read(&url, &mut response)?)
            .map_err(|_| ApiError::new("GitHub diff is not UTF-8"))
    }
    fn comments(&self, repo: &str, pr: u64) -> Result<Vec<Comment>, ApiError> {
        self.pages(&format!("/repos/{repo}/issues/{pr}/comments"))
    }
    fn compare_commits(&self, repo: &str, base: &str, head: &str) -> Result<History, ApiError> {
        self.history(repo, base, head)
    }
    fn pull(&self, repo: &str, number: u64) -> Result<PullRequest, ApiError> {
        self.get(&format!("/repos/{repo}/pulls/{number}"))
    }

    fn pulls(&self, repo: &str, which: Pulls) -> Result<Vec<PullRequest>, ApiError> {
        match which {
            Pulls::All => self.pages(&format!(
                "/repos/{repo}/pulls?state=all&sort=created&direction=asc"
            )),
            Pulls::Open => self.pages(&format!("/repos/{repo}/pulls?state=open")),
            Pulls::RecentlyClosed => self.get(&format!(
                "/repos/{repo}/pulls?state=closed&sort=updated&direction=desc&per_page=100"
            )),
        }
    }

    fn check_runs(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>, ApiError> {
        // Every run, reruns included, not only each check's latest; the runs
        // come wrapped with their count rather than as a bare page.
        let path = format!("/repos/{repo}/commits/{sha}/check-runs?filter=all");
        let mut read = 0;
        paged(&path, self.read_for, |page, left| {
            let got: CheckRuns =
                self.get_within(&format!("{path}&per_page=100&page={page}"), left)?;
            read += got.check_runs.len();
            let more = got.check_runs.len() == PER_PAGE && read < got.total_count;
            Ok(Page {
                items: got.check_runs,
                more,
            })
        })
    }

    fn annotations(&self, repo: &str, run: u64) -> Result<Vec<Annotation>, ApiError> {
        self.pages(&format!("/repos/{repo}/check-runs/{run}/annotations"))
    }

    fn statuses(&self, repo: &str, sha: &str) -> Result<Vec<Status>, ApiError> {
        self.pages(&format!("/repos/{repo}/commits/{sha}/statuses"))
    }

    fn reviews(&self, repo: &str, number: u64) -> Result<Vec<Review>, ApiError> {
        self.pages(&format!("/repos/{repo}/pulls/{number}/reviews"))
    }

    fn commit(&self, repo: &str, sha: &str) -> Result<Commit, ApiError> {
        self.get(&format!("/repos/{repo}/commits/{sha}"))
    }

    fn commit_pulls(&self, repo: &str, sha: &str) -> Result<Vec<u64>, ApiError> {
        let pulls: Vec<PullNumber> = self.pages(&format!("/repos/{repo}/commits/{sha}/pulls"))?;
        Ok(pulls.into_iter().map(|p| p.number).collect())
    }

    fn timeline(&self, repo: &str, number: u64) -> Result<Vec<Event>, ApiError> {
        self.pages(&format!("/repos/{repo}/issues/{number}/timeline"))
    }

    fn merge_base(&self, repo: &str, a: &str, b: &str) -> Result<String, ApiError> {
        // One page of files is all a comparison costs; only its base is read.
        let c: Comparison = self.get(&format!("/repos/{repo}/compare/{a}...{b}?per_page=1"))?;
        Ok(c.merge_base_commit.sha)
    }

    fn files(&self, repo: &str, base: &str, head: &str) -> Result<Paths, ApiError> {
        // Page one of a comparison lists its files, all of them up to
        // GitHub's cap, whatever the page size of its commits.
        let c: Comparison =
            self.get(&format!("/repos/{repo}/compare/{base}...{head}?per_page=1"))?;
        Ok(compared(c.files))
    }
}

pub(crate) fn compared(files: Vec<ComparedFile>) -> Paths {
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
