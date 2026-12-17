//! GitHub misbehaving on cue: what a test can make any call do.

use std::cell::RefCell;

use crate::api::{ApiCause, ApiError, PER_PAGE, Page, READ_FOR, paged};

use super::{Hub, RepoKey, World};

/// Each kind of call the simulated GitHub answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Call {
    Pull,
    Annotations,
    Pulls,
    CheckRuns,
    Statuses,
    Reviews,
    Comments,
    Commit,
    CompareCommits,
    CommitPulls,
    Timeline,
    MergeBase,
    Files,
    Diff,
    Job,
    Artifacts,
    Artifact,
    Keys,
    DefaultBranch,
    Branch,
    Branches,
    CreateBranch,
    DeleteBranch,
    Merge,
    Tree,
    MakeCommit,
    OpenPull,
    PullsFrom,
    Ref,
    RefCommit,
    SetRef,
    Notes,
    SetNotes,
}

/// Which calls a fault is for: a kind, and if a test narrows it, only in
/// one repo or about one PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct On {
    call: Call,
    repo: Option<RepoKey>,
    pr: Option<u64>,
}

impl From<Call> for On {
    fn from(call: Call) -> Self {
        Self {
            call,
            repo: None,
            pr: None,
        }
    }
}

impl Call {
    pub(crate) fn repo(self, repo: &str) -> On {
        On::from(self).repo(repo)
    }

    pub(crate) fn pr(self, pr: u64) -> On {
        On::from(self).pr(pr)
    }
}

impl On {
    pub(crate) fn repo(mut self, repo: &str) -> Self {
        self.repo = Some(RepoKey::new(repo));
        self
    }

    pub(crate) fn pr(mut self, pr: u64) -> Self {
        self.pr = Some(pr);
        self
    }

    fn covers(&self, asked: &Asked<'_>) -> bool {
        self.call == asked.call
            && self.repo.as_ref().is_none_or(|r| r.matches(asked.repo))
            && self.pr.is_none_or(|n| Some(n) == asked.pr)
    }
}

/// One call being answered, as faults see it.
#[derive(Clone)]
pub(super) struct Asked<'a> {
    pub(super) call: Call,
    pub(super) repo: &'a str,
    pub(super) pr: Option<u64>,
}

impl<'a> Asked<'a> {
    pub(super) fn new(call: Call, repo: &'a str) -> Self {
        Self {
            call,
            repo,
            pr: None,
        }
    }

    pub(super) fn pr(mut self, pr: u64) -> Self {
        self.pr = Some(pr);
        self
    }
}

type Race = Box<dyn FnOnce(&Hub)>;

#[derive(Default)]
pub(super) struct Faults {
    /// Calls that fail before doing anything, until healed.
    failing: RefCell<Vec<On>>,
    /// Calls GitHub refuses, doing nothing, with their HTTP status and words, until healed.
    refusing: RefCell<Vec<(On, u16, String)>>,
    /// Writes that are done, and their answer lost, until healed.
    losing: RefCell<Vec<On>>,
    /// Reads that answer from GitHub as it was, until fresh again.
    stale: RefCell<Vec<(On, World)>>,
    /// What happens on GitHub just before a call, once.
    races: RefCell<Vec<(On, Race)>>,
}

impl Hub {
    /// Calls `on` covers fail, doing nothing, until [`Hub::heal`]ed.
    pub(crate) fn fail(&self, on: impl Into<On>) {
        self.faults.failing.borrow_mut().push(on.into());
    }

    /// Calls `on` covers are refused, doing nothing, GitHub saying `said`,
    /// until [`Hub::heal`]ed.
    pub(crate) fn refuse_with(&self, on: impl Into<On>, said: &str) {
        self.refuse_status(on, 403, said);
    }

    /// Calls `on` covers are refused with HTTP `status`, doing nothing,
    /// GitHub saying `said`, until [`Hub::heal`]ed.
    pub(crate) fn refuse_status(&self, on: impl Into<On>, status: u16, said: &str) {
        self.faults
            .refusing
            .borrow_mut()
            .push((on.into(), status, said.into()));
    }

    /// Writes `on` covers are done, and GitHub's answer is lost, until
    /// [`Hub::heal`]ed.
    pub(crate) fn lose(&self, on: impl Into<On>) {
        self.faults.losing.borrow_mut().push(on.into());
    }

    /// Calls of this kind fail and lose nothing any more.
    pub(crate) fn heal(&self, call: Call) {
        self.faults.failing.borrow_mut().retain(|f| f.call != call);
        self.faults
            .refusing
            .borrow_mut()
            .retain(|(f, _, _)| f.call != call);
        self.faults.losing.borrow_mut().retain(|f| f.call != call);
    }

    /// Reads `on` covers answer from GitHub as it is now, whatever
    /// changes, until [`Hub::fresh`]: its lag, one endpoint or one PR
    /// behind the rest.
    pub(crate) fn stale(&self, on: impl Into<On>) {
        let now = self.world.borrow().clone();
        self.faults.stale.borrow_mut().push((on.into(), now));
    }

    /// Reads of this kind catch up.
    pub(crate) fn fresh(&self, call: Call) {
        self.faults
            .stale
            .borrow_mut()
            .retain(|(on, _)| on.call != call);
    }

    /// Just before the next call `on` covers, `then` changes GitHub.
    pub(crate) fn race(&self, on: impl Into<On>, then: impl FnOnce(&Hub) + 'static) {
        self.faults
            .races
            .borrow_mut()
            .push((on.into(), Box::new(then)));
    }

    /// Logs a call, runs what races it, and fails it if it's failing.
    fn begin(&self, asked: &Asked<'_>, args: &[&str]) -> Result<(), ApiError> {
        self.log
            .borrow_mut()
            .push((asked.call, args.iter().map(|a| (*a).to_owned()).collect()));
        let race = {
            let mut races = self.faults.races.borrow_mut();
            races
                .iter()
                .position(|(on, _)| on.covers(asked))
                .map(|i| races.remove(i).1)
        };
        if let Some(race) = race {
            race(self);
        }
        if self.faults.failing.borrow().iter().any(|f| f.covers(asked)) {
            return Err(ApiError::unavailable(
                ApiCause::HttpStatus(500),
                format!("{:?}: Server Error", asked.call),
            ));
        }
        if let Some((_, status, said)) = self
            .faults
            .refusing
            .borrow()
            .iter()
            .find(|(f, _, _)| f.covers(asked))
        {
            return Err(
                ApiError::new(format!("{:?}: http status: {status}: {said}", asked.call))
                    .with_cause(ApiCause::HttpStatus(*status))
                    .saying(said),
            );
        }
        Ok(())
    }

    /// Answers a read, from GitHub as it is or, if it lags, as it was.
    pub(super) fn read<T>(
        &self,
        asked: Asked<'_>,
        args: &[&str],
        answer: impl FnOnce(&World) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        self.begin(&asked, args)?;
        let stale = self.faults.stale.borrow();
        if let Some((_, then)) = stale.iter().find(|(on, _)| on.covers(&asked)) {
            return answer(then);
        }
        drop(stale);
        answer(&self.world.borrow())
    }

    /// Answers a list read as GitHub does, a page of [`PER_PAGE`] at a
    /// time, each page its own call, through the pager the API reads
    /// GitHub's pages with. `list` is the whole list, as it is.
    pub(super) fn read_pages<T: serde::de::DeserializeOwned>(
        &self,
        asked: Asked<'_>,
        args: &[&str],
        list: impl Fn(&World) -> Result<Vec<&serde_json::Value>, ApiError>,
    ) -> Result<Vec<T>, ApiError> {
        paged(&format!("{:?}", asked.call), READ_FOR, |n, _| {
            self.read(asked.clone(), args, |w| {
                let all = list(w)?;
                let from = ((n - 1) * PER_PAGE).min(all.len());
                let to = (n * PER_PAGE).min(all.len());
                Ok(Page {
                    items: (all[from..to].iter())
                        .map(|v| super::parse(&w.shown(v)))
                        .collect(),
                    more: to < all.len(),
                })
            })
        })
    }

    /// Makes a write, and loses its answer if it's losing.
    pub(super) fn write<T>(
        &self,
        asked: Asked<'_>,
        args: &[&str],
        make: impl FnOnce() -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        self.begin(&asked, args)?;
        let made = make()?;
        if self.faults.losing.borrow().iter().any(|f| f.covers(&asked)) {
            return Err(ApiError::unavailable(
                ApiCause::Io(std::io::ErrorKind::ConnectionReset),
                format!("{:?}: answer lost", asked.call),
            ));
        }
        Ok(made)
    }
}
