//! A reader written outside this crate, as the machine's judge has one in
//! its tests: it implements [`Source`], [`Branches`] and [`flow::Read`] from
//! the public API alone, method by method.
//!
//! It names every method those traits require and nothing else, so it stops
//! building the moment one of them asks for something new. That is the
//! point. A method added without a default breaks every such reader at its
//! next pin of this crate, where nothing here would have said so. Give a new
//! method a default, or add it here knowing the readers outside need it in
//! the same change that moves their pin.

use std::collections::BTreeMap;

use conary_core::policy::Paths;
use conary_github::api::{
    Annotation, CheckRun, Comment, Commit, Event, History, PullRequest, Pulls, Review, Status,
    User, WorkflowRun,
};
use conary_github::branches::{Branches, Merged};
use conary_github::flow::{self, Snapshot};
use conary_github::{ApiError, Source};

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

impl flow::Read for Outside {
    fn issues(&self, _: &str) -> Result<Vec<flow::Issue>, ApiError> {
        none()
    }
    fn pushes(&self, _: &str, _: &str) -> Result<BTreeMap<String, User>, ApiError> {
        none()
    }
    fn snapshot(&self, _: &str, _: u64) -> Result<Snapshot, ApiError> {
        none()
    }
    fn dispatched_run(&self, _: &str, _: u64) -> Result<Option<WorkflowRun>, ApiError> {
        none()
    }
    fn workflow_runs(&self, _: &str, _: &str, _: u64) -> Result<Vec<WorkflowRun>, ApiError> {
        none()
    }
}

/// A reader that says nothing of rate limits has met none: a pass reading
/// through it is never stopped for one.
#[test]
fn a_reader_written_outside_builds_and_has_met_no_limit() {
    let reader: &dyn flow::Read = &Outside;
    assert!(reader.limited().is_none());
}
