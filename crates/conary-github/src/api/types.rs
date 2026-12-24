//! GitHub's REST answers as the flow reads them, the errors of asking, and
//! [`Source`], the read-only calls ingest needs. REST only: it's billed per
//! call, not by the shape of the query, and every automation on the box
//! shares the quota. What asks is conary-github's `Api`, over HTTP, or the
//! simulator in tests: this crate has no HTTP client.

use std::time::Duration;

use serde::Deserialize;

use conary_core::policy::raises;

/// An account as GitHub names one: its login, a label a rename changes, and
/// its numeric id, which says whose it is ([`crate::account`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct User {
    pub login: String,
    pub id: u64,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Ref {
    pub sha: String,
    #[serde(rename = "ref")]
    pub name: String,
    /// The repository the branch is in; null for a deleted fork's head.
    pub repo: Option<RefRepo>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RefRepo {
    /// `owner/name`.
    pub full_name: Option<String>,
    pub default_branch: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub state: String,
    pub title: String,
    pub body: Option<String>,
    pub user: User,
    pub merged: Option<bool>,
    pub created_at: Option<String>,
    /// When anything about the PR itself last changed: a push, a retarget,
    /// a close or reopen, an edit, a comment. To the second.
    pub updated_at: Option<String>,
    pub merged_at: Option<String>,
    #[serde(default)]
    pub merged_by: Option<User>,
    pub merge_commit_sha: Option<String>,
    pub auto_merge: Option<serde_json::Value>,
    pub base: Ref,
    pub head: Ref,
    #[serde(default)]
    pub labels: Vec<Label>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Label {
    pub name: String,
}

impl PullRequest {
    /// The labels among its own that raise its class ([`raises`]).
    pub fn raises(&self) -> Vec<String> {
        raises(self.labels.iter().map(|l| l.name.as_str()))
    }

    /// The list endpoint leaves out `merged`; `merged_at` is on both.
    pub fn is_merged(&self) -> bool {
        self.merged.unwrap_or(false) || self.merged_at.is_some()
    }

    /// Whether the PR is against its repository's trunk, the default branch.
    pub fn targets_trunk(&self) -> bool {
        self.base
            .repo
            .as_ref()
            .is_some_and(|r| r.default_branch == self.base.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CheckRun {
    /// GitHub's id for the run. A rerun is a new run, with a higher id.
    pub id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub html_url: Option<String>,
    pub started_at: Option<String>,
    /// The suite it ran in: one workflow run's, under GitHub Actions. A
    /// rerun is in the suite of the run it reruns.
    pub check_suite: Option<CheckSuite>,
    /// What it reports: a service producer's signed statement rides in its
    /// text (`docs/ci-attestation.md`, service producer attestations).
    #[serde(default)]
    pub output: Option<CheckOutput>,
    /// The App that made it, as GitHub's REST answer names it: none when
    /// the answer didn't say.
    #[serde(default)]
    pub app: Option<CheckApp>,
}

impl CheckRun {
    /// Whether GitHub Actions made it: a job, which only CI's attestation
    /// can prove.
    pub fn by_actions(&self) -> bool {
        self.app
            .as_ref()
            .is_some_and(|a| a.slug == "github-actions")
    }
}

/// The App that made a check run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CheckApp {
    pub slug: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct CheckOutput {
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CheckSuite {
    pub id: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Status {
    pub context: String,
    pub state: String,
    pub description: Option<String>,
    pub target_url: Option<String>,
    pub created_at: Option<String>,
    /// Who posted it: anyone who can push can post any context.
    pub creator: Option<User>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Review {
    pub id: Option<u64>,
    pub state: Option<String>,
    pub user: Option<User>,
    pub body: Option<String>,
    pub commit_id: Option<String>,
    pub html_url: Option<String>,
    pub submitted_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Comment {
    pub user: Option<User>,
    pub body: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub html_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Parent {
    pub sha: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Commit {
    pub sha: String,
    pub parents: Vec<Parent>,
    /// The GitHub account the committer's email belongs to.
    pub committer: Option<Login>,
    pub commit: Option<CommitDetail>,
}

impl Commit {
    /// Whether GitHub itself made this commit, merging a PR from the web or
    /// the API: committed as its `web-flow` account, by id, and signed with
    /// GitHub's key. A merge made locally and pushed can't be.
    pub fn made_by_github(&self) -> bool {
        /// GitHub's `web-flow` account's id.
        const WEB_FLOW: u64 = 19_864_447;
        self.committer.as_ref().is_some_and(|c| c.id == WEB_FLOW)
            && self
                .commit
                .as_ref()
                .and_then(|c| c.verification.as_ref())
                .is_some_and(|v| v.verified)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Login {
    pub login: String,
    pub id: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommitDetail {
    pub message: Option<String>,
    pub author: Option<Identity>,
    pub committer: Option<Identity>,
    pub verification: Option<Verification>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Identity {
    pub email: Option<String>,
    #[serde(default)]
    pub date: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Verification {
    pub verified: bool,
}

/// Something that happened to a PR, from its timeline: retargeted, closed or
/// reopened among the rest.
#[derive(Debug, Clone, Deserialize)]
pub struct Event {
    pub event: Option<String>,
    pub created_at: Option<String>,
    /// The commit an event refers to (for `merged`, the merge commit on trunk).
    #[serde(default)]
    pub commit_id: Option<String>,
    /// Who did it: a `User` or a `Bot`, or `None` for a deleted account.
    pub actor: Option<User>,
    /// The label a `labeled` or `unlabeled` event is about.
    pub label: Option<Label>,
}

/// One note GitHub made on a check run: its level (`notice`, `warning` or
/// `failure`) and its words.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Annotation {
    #[serde(rename = "annotation_level", default)]
    pub level: String,
    pub message: String,
}

pub use error::{ApiCause, ApiError, unavailable};
pub use limit::{MAX_WAIT, Stop, UNSAID_WAIT, holding, limit};

/// The longest one paged read may take, all its pages: one of thousands of
/// pages goes on reading, and one whose pages keep coming slowly is cut off
/// as GitHub unavailable, its pass booked again, rather than holding the
/// pass. Each page's call is cut off at what's left of it.
pub const READ_FOR: Duration = Duration::from_secs(5 * 60);

/// The most GitHub answers in one page.
pub const PER_PAGE: usize = 100;

/// One page of a paged read: what it held, and whether GitHub has more.
pub struct Page<T> {
    pub items: Vec<T>,
    pub more: bool,
}

/// Reads `what` page by page to the end of its data, asking `page` for each
/// from the first with what's left of `within`, the read's deadline. Past
/// it, the read fails as GitHub unavailable, as a call cut off does.
pub fn paged<T>(
    what: &str,
    within: Duration,
    mut page: impl FnMut(usize, Duration) -> Result<Page<T>, ApiError>,
) -> Result<Vec<T>, ApiError> {
    let start = std::time::Instant::now();
    let mut all = Vec::new();
    for n in 1.. {
        let left = within.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Err(ApiError::unavailable(
                ApiCause::PagedTimeout {
                    within_secs: u32::try_from(within.as_secs()).unwrap_or(u32::MAX),
                    pages: u32::try_from(n - 1).unwrap_or(u32::MAX),
                },
                format!(
                    "{what}: not read in full within {}s, {} pages in",
                    within.as_secs(),
                    n - 1
                ),
            ));
        }
        let got = page(n, left)?;
        all.extend(got.items);
        if !got.more {
            break;
        }
    }
    Ok(all)
}

mod error;
mod history;
pub use history::History;
mod limit;
mod source;
pub use source::{COMPARED_FILES, ComparedFile, Comparison, Pulls, Source, compared};
