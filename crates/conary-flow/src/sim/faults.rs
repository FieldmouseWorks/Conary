//! GitHub misbehaving on cue: what a test can make any call do.

use std::cell::{Cell, RefCell};

use crate::api::{ApiCause, ApiError, PER_PAGE, Page, READ_FOR, Stop, paged};
use crate::train::Mark;

use super::{Hub, RepoKey, World};

/// Each kind of call the simulated GitHub answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Call {
    Pull,
    FlowSnapshot,
    CheckSuites,
    FlowStatus,
    FlowStage,
    FlowComment,
    OpenIssue,
    Issues,
    FlowReply,
    FlowResolve,
    FlowUpdate,
    FlowRerun,
    FlowRerunFailedJobs,
    FlowRerequest,
    FlowClose,
    FlowOwner,
    FlowDisable,
    Dispatch,
    CancelRun,
    WorkflowRuns,
    Annotations,
    Pulls,
    CheckRuns,
    Statuses,
    Reviews,
    Comments,
    Commit,
    CompareCommits,
    Pushes,
    CommitPulls,
    Timeline,
    MergeBase,
    Files,
    Diff,
    Job,
    WorkflowRun,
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
    Mark,
    Land,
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
/// one repo, about one PR, or posting one kind of the train's status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct On {
    call: Call,
    repo: Option<RepoKey>,
    pr: Option<u64>,
    mark: Option<Mark>,
    arg: Option<String>,
}

impl From<Call> for On {
    fn from(call: Call) -> Self {
        Self {
            call,
            repo: None,
            pr: None,
            mark: None,
            arg: None,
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

    pub(crate) fn with(self, arg: &str) -> On {
        On::from(self).with(arg)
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

    pub(crate) fn mark(mut self, mark: Mark) -> Self {
        self.mark = Some(mark);
        self
    }

    /// Only calls one of whose arguments is `arg`: a head's, say.
    pub(crate) fn with(mut self, arg: &str) -> Self {
        self.arg = Some(arg.into());
        self
    }

    fn covers(&self, asked: &Asked<'_>, args: &[&str]) -> bool {
        self.arg.as_deref().is_none_or(|a| args.contains(&a))
            && self.call == asked.call
            && self.repo.as_ref().is_none_or(|r| r.matches(asked.repo))
            && self.pr.is_none_or(|n| Some(n) == asked.pr)
            && self.mark.is_none_or(|m| Some(m) == asked.mark)
    }
}

/// One call being answered, as faults see it.
#[derive(Clone)]
pub(super) struct Asked<'a> {
    pub(super) call: Call,
    pub(super) repo: &'a str,
    pub(super) pr: Option<u64>,
    pub(super) mark: Option<Mark>,
}

impl<'a> Asked<'a> {
    pub(super) fn new(call: Call, repo: &'a str) -> Self {
        Self {
            call,
            repo,
            pr: None,
            mark: None,
        }
    }

    pub(super) fn pr(mut self, pr: u64) -> Self {
        self.pr = Some(pr);
        self
    }

    pub(super) fn mark(mut self, mark: Mark) -> Self {
        self.mark = Some(mark);
        self
    }
}

type Race = Box<dyn FnOnce(&Hub)>;
type Watch = Box<dyn Fn(&Hub)>;

#[derive(Default)]
pub(super) struct Faults {
    /// Calls that fail before doing anything, until healed.
    failing: RefCell<Vec<On>>,
    /// Calls GitHub refuses, doing nothing, with their HTTP status and words, until healed.
    refusing: RefCell<Vec<(On, u16, String)>>,
    /// Calls that meet GitHub's secondary rate limit, with the wait it gives
    /// if any, until healed.
    limiting: RefCell<Vec<(On, Option<u64>)>>,
    /// The first rate limit met: every call after it fails with it, unasked
    /// and unlogged, as the flow's API does.
    pub(super) stop: Stop,
    /// Writes that are done, and their answer lost, until healed.
    losing: RefCell<Vec<On>>,
    /// Reads that answer from GitHub as it was, until fresh again.
    stale: RefCell<Vec<(On, World)>>,
    /// What happens on GitHub just before a call, once.
    races: RefCell<Vec<(On, Race)>>,
    /// What's run just before every call.
    watch: RefCell<Option<Watch>>,
    /// How many calls go before the one that fails, of whatever kind, once.
    nth: Cell<Option<usize>>,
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

    /// Calls `on` covers meet GitHub's secondary rate limit, doing nothing,
    /// GitHub asking to be left alone `retry_after` seconds if it says, until
    /// [`Hub::heal`]ed. Once one is met, every call fails with it unasked.
    pub(crate) fn limit(&self, on: impl Into<On>, retry_after: Option<u64>) {
        self.faults
            .limiting
            .borrow_mut()
            .push((on.into(), retry_after));
    }

    /// Every call's kind, in the order asked: a call failed unasked, after
    /// a limit, isn't one.
    pub(crate) fn calls(&self) -> Vec<Call> {
        self.log.borrow().iter().map(|(c, _)| *c).collect()
    }

    /// A new pass asks through an API of its own: the limit the last one
    /// met is forgotten, and what's limiting still limits.
    pub(crate) fn new_pass(&self) {
        self.faults.stop.forget();
    }

    /// Writes `on` covers are done, and GitHub's answer is lost, until
    /// [`Hub::heal`]ed.
    pub(crate) fn lose(&self, on: impl Into<On>) {
        self.faults.losing.borrow_mut().push(on.into());
    }

    /// The call `n` calls from now (the next one at 0), whatever it is,
    /// fails as GitHub's own error, doing nothing, and only it: one sweep
    /// fails each call of a pass in turn.
    pub(crate) fn fail_call(&self, n: usize) {
        self.faults.nth.set(Some(n));
    }

    /// Calls of this kind fail and lose nothing any more.
    pub(crate) fn heal(&self, call: Call) {
        self.faults.failing.borrow_mut().retain(|f| f.call != call);
        self.faults
            .refusing
            .borrow_mut()
            .retain(|(f, _, _)| f.call != call);
        self.faults.losing.borrow_mut().retain(|f| f.call != call);
        self.faults
            .limiting
            .borrow_mut()
            .retain(|(f, _)| f.call != call);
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

    /// Just before every call from now on, `each` sees GitHub and may change
    /// it. A call `each` makes itself isn't watched.
    pub(crate) fn watch(&self, each: impl Fn(&Hub) + 'static) {
        *self.faults.watch.borrow_mut() = Some(Box::new(each));
    }

    /// Runs what watches, logs a call, runs what races it, and fails it if
    /// it's failing.
    fn begin(&self, asked: &Asked<'_>, args: &[&str]) -> Result<(), ApiError> {
        if let Some(limit) = self.faults.stop.met() {
            return Err(limit);
        }
        let watch = self.faults.watch.take();
        if let Some(watch) = watch {
            watch(self);
            *self.faults.watch.borrow_mut() = Some(watch);
        }
        self.log
            .borrow_mut()
            .push((asked.call, args.iter().map(|a| (*a).to_owned()).collect()));
        let race = {
            let mut races = self.faults.races.borrow_mut();
            races
                .iter()
                .position(|(on, _)| on.covers(asked, args))
                .map(|i| races.remove(i).1)
        };
        if let Some(race) = race {
            race(self);
        }
        match self.faults.nth.get() {
            Some(0) => {
                self.faults.nth.set(None);
                return Err(ApiError::unavailable(
                    ApiCause::HttpStatus(500),
                    format!("{:?}: Server Error", asked.call),
                ));
            }
            Some(n) => self.faults.nth.set(Some(n - 1)),
            None => {}
        }
        let limit = self
            .faults
            .limiting
            .borrow()
            .iter()
            .find(|(f, _)| f.covers(asked, args))
            .map(|(_, wait)| *wait);
        if let Some(wait) = limit {
            let limit = ApiError::unavailable(
                ApiCause::SecondaryRateLimit(403),
                format!("{:?}: http status: 403: secondary rate limit", asked.call),
            );
            let limit = crate::api::holding(limit, wait);
            self.faults.stop.meet(&limit);
            return Err(limit);
        }
        if self
            .faults
            .failing
            .borrow()
            .iter()
            .any(|f| f.covers(asked, args))
        {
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
            .find(|(f, _, _)| f.covers(asked, args))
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
        if let Some((_, then)) = stale.iter().find(|(on, _)| on.covers(&asked, args)) {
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
        if self
            .faults
            .losing
            .borrow()
            .iter()
            .any(|f| f.covers(&asked, args))
        {
            return Err(ApiError::unavailable(
                ApiCause::Io(std::io::ErrorKind::ConnectionReset),
                format!("{:?}: answer lost", asked.call),
            ));
        }
        Ok(made)
    }
}
