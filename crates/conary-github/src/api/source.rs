//! [`Source`] on [`Api`]: the read-only GitHub calls ingest needs, over
//! REST.

use super::conditional::Media;
use super::{
    Annotation, Api, ApiCause, ApiError, CheckRun, Comment, Commit, Comparison, Event, History,
    Page, PullNumber, PullRequest, Pulls, Review, Source, Status, compared, paged,
};
use conary_core::policy::Paths;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct CheckRuns {
    total_count: usize,
    check_runs: Vec<CheckRun>,
}

impl Source for Api {
    fn diff(&self, repo: &str, base: &str, head: &str) -> Result<String, ApiError> {
        // Asked on condition like any read, under a key of its own: GitHub's
        // ETag for a comparison's diff isn't its JSON's.
        let path = format!("/repos/{repo}/compare/{base}...{head}");
        self.read_found(&path, self.call_for, Media::Diff, |body| {
            String::from_utf8(body.to_vec()).map_err(|_| ApiError::new("GitHub diff is not UTF-8"))
        })?
        .ok_or_else(|| {
            ApiError::new(format!("{}{path}: not found", self.base))
                .with_cause(ApiCause::HttpStatus(404))
        })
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
        // come wrapped with their count rather than as a bare page. Track
        // unique run IDs across pages and fail closed if a page yields no new
        // runs while `total_count` still indicates unread entries.
        let path = format!("/repos/{repo}/commits/{sha}/check-runs?filter=all");
        let mut seen: std::collections::HashMap<u64, CheckRun> = std::collections::HashMap::new();
        let mut expected_total: Option<usize> = None;
        paged(&path, self.read_for, |page, left| {
            let got: CheckRuns =
                self.get_within(&format!("{path}&per_page=100&page={page}"), left)?;
            match expected_total {
                None => expected_total = Some(got.total_count),
                Some(prev_total) if got.total_count != prev_total => {
                    return Err(ApiError::new(format!(
                        "{}{path}: inconsistent check-runs total_count across pagination pages (was {prev_total}, now {})",
                        self.base, got.total_count
                    )));
                }
                Some(_) => {}
            }
            let total = expected_total.unwrap_or(got.total_count);
            let mut fresh = Vec::with_capacity(got.check_runs.len());
            for run in got.check_runs {
                if let Some(prev) = seen.get(&run.id) {
                    if prev != &run {
                        return Err(ApiError::new(format!(
                            "{}{path}: conflicting check-run payload for id {} across pagination pages",
                            self.base, run.id
                        )));
                    }
                    continue;
                }
                seen.insert(run.id, run.clone());
                fresh.push(run);
            }
            if fresh.is_empty() && seen.len() < total {
                return Err(ApiError::new(format!(
                    "{}{path}: incomplete check-runs response ({} unique of {total} read)",
                    self.base,
                    seen.len(),
                )));
            }
            let more = seen.len() < total;
            Ok(Page { items: fresh, more })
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
        // GitHub's cap, whatever the page size of its commits. Fail closed
        // when GitHub omits the `files` array rather than treating it as empty.
        let path = format!("/repos/{repo}/compare/{base}...{head}?per_page=1");
        let c: Comparison = self.get(&path)?;
        let files = c.files.ok_or_else(|| {
            ApiError::new(format!("{}{path}: comparison omitted `files`", self.base))
        })?;
        Ok(compared(files))
    }
}
