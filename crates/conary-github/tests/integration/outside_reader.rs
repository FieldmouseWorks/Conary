//! A reader written outside this crate: it implements [`Source`],
//! [`Branches`], and [`Actions`] (hence [`Verify`]) from the public API
//! alone, method by method.

use conary_core::policy::Paths;
use conary_github::Source;
use conary_github::api::{
    Annotation, ApiError, CheckRun, Comment, Commit, Event, History, PullRequest, Pulls, Review,
    Status,
};
use conary_github::attest::{Actions, Artifact, Job, Key, Verify};
use conary_github::branches::{Branches, Merged};

/// It answers nothing: only that it builds, and what it's given by default.
struct Outside;

fn none<T>() -> Result<T, ApiError> {
    Err(ApiError::new("an outside reader answers nothing"))
}

impl Source for Outside {
    fn diff(&self, _: &str, _: &str, _: &str) -> Result<String, ApiError> {
        none()
    }
    fn comments(&self, _: &str, _: u64) -> Result<Vec<Comment>, ApiError> {
        none()
    }
    fn compare_commits(&self, _: &str, _: &str, _: &str) -> Result<History, ApiError> {
        none()
    }
    fn pull(&self, _: &str, _: u64) -> Result<PullRequest, ApiError> {
        none()
    }
    fn pulls(&self, _: &str, _: Pulls) -> Result<Vec<PullRequest>, ApiError> {
        none()
    }
    fn check_runs(&self, _: &str, _: &str) -> Result<Vec<CheckRun>, ApiError> {
        none()
    }
    fn annotations(&self, _: &str, _: u64) -> Result<Vec<Annotation>, ApiError> {
        none()
    }
    fn statuses(&self, _: &str, _: &str) -> Result<Vec<Status>, ApiError> {
        none()
    }
    fn reviews(&self, _: &str, _: u64) -> Result<Vec<Review>, ApiError> {
        none()
    }
    fn commit(&self, _: &str, _: &str) -> Result<Commit, ApiError> {
        none()
    }
    fn commit_pulls(&self, _: &str, _: &str) -> Result<Vec<u64>, ApiError> {
        none()
    }
    fn timeline(&self, _: &str, _: u64) -> Result<Vec<Event>, ApiError> {
        none()
    }
    fn merge_base(&self, _: &str, _: &str, _: &str) -> Result<String, ApiError> {
        none()
    }
    fn files(&self, _: &str, _: &str, _: &str) -> Result<Paths, ApiError> {
        none()
    }
}

impl Branches for Outside {
    fn default_branch(&self, _: &str) -> Result<String, ApiError> {
        none()
    }
    fn branch(&self, _: &str, _: &str) -> Result<Option<String>, ApiError> {
        none()
    }
    fn branches(&self, _: &str, _: &str) -> Result<Vec<String>, ApiError> {
        none()
    }
    fn create_branch(&self, _: &str, _: &str, _: &str) -> Result<(), ApiError> {
        none()
    }
    fn delete_branch(&self, _: &str, _: &str) -> Result<(), ApiError> {
        none()
    }
    fn merge(&self, _: &str, _: &str, _: &str, _: &str) -> Result<Merged, ApiError> {
        none()
    }
    fn tree(&self, _: &str, _: &str) -> Result<String, ApiError> {
        none()
    }
}

impl Actions for Outside {
    fn job(&self, _: &str, _: u64) -> Result<Option<Job>, ApiError> {
        none()
    }
    fn artifacts(&self, _: &str, _: u64) -> Result<Vec<Artifact>, ApiError> {
        none()
    }
    fn artifact(&self, _: &str, _: u64) -> Result<Vec<u8>, ApiError> {
        none()
    }
    fn keys(&self) -> Result<Vec<Key>, ApiError> {
        none()
    }
}

/// An outside verifier implementing [`Source`], [`Branches`], and
/// [`Actions`] satisfies [`Verify`] cleanly.
#[test]
fn an_outside_reader_satisfies_verify() {
    let source: &dyn Source = &Outside;
    let verify: &dyn Verify = &Outside;
    assert!(source.pull("o/r", 1).is_err());
    assert!(verify.default_branch("o/r").is_err());
}
