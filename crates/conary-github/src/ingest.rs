//! A pull request's state on GitHub, as ledger ops. Ingest reads the PR as it
//! is now and records whatever the ledger doesn't hold yet, so running it on
//! every PR event builds up the change's history, and running it twice
//! records nothing the second time.
//!
//! It only ever reads GitHub. Evidence is recorded as GitHub reports it and is
//! never counted for landing here (burrow's `docs/CANON.md`).

use std::sync::LazyLock;

use regex::Regex;

use conary_core::ledger::{Change, Invalid, Status};
use conary_core::op::{Actor, ActorKind, Authority, Body, CheckKind, Outcome, Repo};
use conary_core::store::StoreError;
use conary_core::{ChangeId, CommitId, RevisionId, Store};

use crate::account::Accounts;
use crate::api::{
    ApiError, CheckRun, Comment, Commit, Event, PullRequest, Pulls, Review, Source,
    Status as CommitStatus,
};
use crate::bases::BasesError;
use crate::undo::Marker as Undo;

/// What ingest trusts, from the machine's configuration. Both are needed:
/// without them no merge could be told from a bypass.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// The steward's accounts: its GitHub App's bot, `SLUG[bot]`, by its id
    /// ([`crate::account`]). The review markers it put on the reviews it
    /// posted, before the reviewer posted its own, are recorded as reviews,
    /// and only its own statuses are its word. Anyone else's marker is text
    /// in a comment.
    pub reviewers: Accounts,
    /// The reviewer's accounts, by id: what they say of a head is recorded
    /// as a review, never attested (burrow's `docs/CANON.md`). None records
    /// no reviewer's word.
    pub review_authors: Accounts,
    /// The reviewer protocol adapter used to parse `review_authors`'s posts
    /// and name their review check in the ledger.
    pub review_adapter: crate::flow::ReviewAdapter,
    /// The steward's own status contexts. Its "settled" status is its landing
    /// decision, not evidence about the change, and a merge into trunk is a
    /// landing only on a head it settled. The train's own status is neither,
    /// whether it's listed or not: [`Config::settles`] and
    /// [`Config::is_check`] each leave it out.
    pub own_contexts: Vec<String>,
}

impl Config {
    /// Whether a status in `context` is a check's result about its commit:
    /// neither the steward's word nor the train's own status.
    pub(crate) fn is_check(&self, context: &str) -> bool {
        !self.own_contexts.iter().any(|c| c == context) && context != crate::train::CONTEXT
    }

    /// Whether `status` is the steward's word on whether its commit may land:
    /// in one of its own contexts and posted by one of its accounts. Anyone
    /// who can push can post its context; only the steward's own accounts
    /// say it, by id, whatever their logins are now.
    /// The train's status never is, listed or not: it says where the train
    /// is, not whether the steward settled the head, and its pending, newer
    /// than the success a PR joined on, would unsettle every PR in the train.
    /// So every writer reads one merge alike, whatever its list holds.
    pub(crate) fn settles(&self, status: &CommitStatus) -> bool {
        status.context != crate::train::CONTEXT
            && self.own_contexts.contains(&status.context)
            && self.reviewers.has(status.creator.as_ref())
    }

    pub(crate) fn check(&self) -> Result<(), IngestError> {
        if self.reviewers.is_empty() {
            return Err(IngestError::Config("no reviewer accounts: the steward's"));
        }
        if !(self.own_contexts.iter()).any(|c| c != crate::train::CONTEXT) {
            return Err(IngestError::Config(
                "no own status contexts: the steward's settled status",
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum IngestError {
    Api(ApiError),
    Store(StoreError),
    /// GitHub's answer is missing something or isn't what it says.
    Malformed(String),
    /// No randomness for a new change id.
    Random(String),
    /// What ingest needs to know isn't configured; nothing was read.
    Config(&'static str),
    /// The merge-base cache beside the ledger can't be read or added to.
    Cache(std::io::Error),
    /// An unrecorded PR on one of the repo's own undo branches that can't
    /// be read as the undo it says it is. It's never read as an ordinary
    /// PR, and a sync refuses it alone ([`Synced::refused`]).
    Undo(Refusal),
}

/// Why an undo PR was refused, before anything of it was recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Its marker can't be read.
    Marker(String),
    /// Its marker gives no reason.
    Reason,
}

impl std::fmt::Display for IngestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api(e) => e.fmt(f),
            Self::Store(e) => e.fmt(f),
            Self::Malformed(what) => write!(f, "GitHub sent {what}"),
            Self::Random(e) => write!(f, "no randomness for a change id: {e}"),
            Self::Config(what) => write!(f, "{what} isn't configured"),
            Self::Cache(e) => write!(f, "merge-base cache: {e}"),
            Self::Undo(Refusal::Marker(what)) => write!(f, "an undo's marker: {what}"),
            Self::Undo(Refusal::Reason) => f.write_str("an undo with no reason"),
        }
    }
}

impl std::error::Error for IngestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Api(e) => Some(e),
            _ => None,
        }
    }
}

impl From<ApiError> for IngestError {
    fn from(e: ApiError) -> Self {
        Self::Api(e)
    }
}

impl From<StoreError> for IngestError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<BasesError> for IngestError {
    fn from(e: BasesError) -> Self {
        match e {
            BasesError::Api(e) => Self::Api(e),
            BasesError::Io(e) => Self::Cache(e),
        }
    }
}

/// What one PR's ingest did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ingested {
    pub change: ChangeId,
    /// The change's PR's number.
    pub pr: u64,
    /// The PR's head on its base as GitHub shows it now.
    pub revision: RevisionId,
    /// Ops written; 0 when the ledger already held everything.
    pub recorded: usize,
    /// Whether the steward's latest word on the head, since the PR's last
    /// retarget and before its merge, is that it's settled.
    pub settled: bool,
}

/// Ingests one PR, read fresh from GitHub.
pub fn pull(
    store: &mut Store,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    number: u64,
) -> Result<Ingested, IngestError> {
    pulled(store, source, config, repo, number).map(|(got, _)| got)
}

/// [`pull`], and the PR as GitHub showed it.
pub(crate) fn pulled(
    store: &mut Store,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    number: u64,
) -> Result<(Ingested, PullRequest), IngestError> {
    config.check()?;
    let full = repo.to_string();
    let pr = source.pull(&full, number)?;
    let base = base(source, repo, &pr)?;
    let read = Read::of(source, &full, &pr)?;
    Ok((record(store, source, config, repo, &pr, base, read)?, pr))
}

mod submission;
pub(crate) use submission::{CLEANUP, Permission, Submission};

pub(crate) fn submitted(
    store: &mut Store,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    pr: &PullRequest,
    submissions: &[Submission],
) -> Result<Ingested, IngestError> {
    config.check()?;
    let base = base(source, repo, pr)?;
    let read = Read::of(source, &repo.to_string(), pr)?;
    record_with_submission(store, source, config, repo, pr, base, read, submissions)
}

/// Where the head branched from the base branch: the tree the PR's diff and
/// its review are against, which trunk moving doesn't change.
fn base(source: &dyn Source, repo: &Repo, pr: &PullRequest) -> Result<CommitId, IngestError> {
    commit(&source.merge_base(&repo.to_string(), &pr.base.sha, &pr.head.sha)?)
}

/// Ingests every PR in the repo, oldest first. An undo PR it can't read is
/// refused alone, as a [`sync`] refuses one.
pub fn backfill(
    store: &mut Store,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
) -> Result<Synced, IngestError> {
    config.check()?;
    let mut got = Synced::default();
    for pr in source.pulls(&repo.to_string(), Pulls::All)? {
        let base = base(source, repo, &pr)?;
        let read = Read::of(source, &repo.to_string(), &pr)?;
        got.take(
            pr.number,
            record(store, source, config, repo, &pr, base, read),
        )?;
    }
    Ok(got)
}

mod sync;
pub use sync::{Gathered, Refused, Synced, gather, sync};

mod pass;
pub use pass::{Ended, Stopped, Target, sync_all};

pub(crate) fn commit(sha: &str) -> Result<CommitId, IngestError> {
    sha.parse()
        .map_err(|_| IngestError::Malformed(format!("{sha:?} as a commit id")))
}

/// Parses GitHub's RFC 3339 merge timestamp into milliseconds since the Unix epoch.
pub(crate) fn parse_merge_time(at: &str) -> Result<i64, IngestError> {
    at.parse::<jiff::Timestamp>()
        .map(|t| t.as_millisecond())
        .map_err(|_| IngestError::Malformed(format!("a merge time {at:?} that doesn't parse")))
}

/// Records what the ledger doesn't already hold.
struct Writer<'a> {
    store: &'a mut Store,
    recorded: usize,
    /// Where the PR came from, so a competing undo can be read again.
    source: &'a dyn Source,
    config: &'a Config,
    repo: &'a Repo,
}

impl Writer<'_> {
    fn record(&mut self, body: Body) -> Result<(), IngestError> {
        match self.store.record(body) {
            Ok(_) => {
                self.recorded += 1;
                Ok(())
            }
            Err(StoreError::Invalid(Invalid::Duplicate)) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Records the change as the undo its marker says, unless it's recorded
    /// as one already. Another undo of what it reverts in effect, it's
    /// closed first, so it's recorded beside that one and has to make way to
    /// land. A marker naming what can't be undone is only text.
    fn undo(&mut self, change: ChangeId, marker: Undo) -> Result<(), IngestError> {
        let held = self.store.ledger().change(change);
        if held.is_some_and(|c| c.undo.is_some()) {
            return Ok(());
        }
        if matches!(marker.asked, conary_core::op::Asked::Since { .. }) {
            self.recorded += crate::undo::order::fill_legacy_times(
                self.store,
                self.source,
                self.repo,
                &marker.reverts,
            )?;
        }
        let undo = || Body::Undo {
            change,
            reverts: marker.reverts.clone(),
            asked: marker.asked.clone(),
            reason: Some(marker.reason.clone()),
        };
        let refused = |e: &IngestError| matches!(e, IngestError::Store(StoreError::Invalid(_)));
        match self.record(undo()) {
            Err(IngestError::Store(StoreError::Invalid(Invalid::AlreadyUndone { .. }))) => {
                self.record(Body::Close { change })?;
                self.record(undo())
                    .or_else(|e| if refused(&e) { Ok(()) } else { Err(e) })
            }
            Err(e) if refused(&e) => Ok(()),
            got => got,
        }
    }

    /// Whether the change can take effect: true unless it's an undo with
    /// another undo of what it reverts in its way, and recorded reopened if
    /// the ledger holds it closed. One in its way stays closed here, so the
    /// train never takes it, and its merge, if it comes, is trunk moving
    /// outside Conary.
    ///
    /// Landing at `merged`, another undo is in its way if it landed on trunk
    /// first, by the ledger or by GitHub's merge times. Held closed here, one
    /// open on GitHub then is in its way too: it was in effect, or racing
    /// this one. GitHub's timelines say which, so the order PRs are read in
    /// can't let a later closing make way for a merge it didn't, or a later
    /// merge win over an earlier one. Reopened as an open PR, another is in
    /// its way if it's landed, or the ledger holds it open and GitHub
    /// doesn't show it closed now: a sync reads open PRs before closed ones,
    /// so the ledger's word alone is no reason to keep this one closed. One
    /// the ledger holds open that GitHub shows out of the way is recorded
    /// closed first.
    fn make_way(&mut self, change: ChangeId, merged: Option<&str>) -> Result<bool, IngestError> {
        let ledger = self.store.ledger();
        let held = ledger.change(change).expect("observed");
        let held_open = held.status() == Status::Open;
        let mut rivals: Vec<(ChangeId, u64, Status)> = Vec::new();
        for &id in held.undo.as_ref().map_or(&[][..], |u| &u.reverts) {
            let undos = &ledger
                .change(id)
                .expect("an undo's changes are held")
                .undone_by;
            for &u in undos {
                let c = ledger.change(u).expect("its undos are held");
                if u != change && !rivals.iter().any(|&(r, ..)| r == u) {
                    rivals.push((u, c.pr, c.status()));
                }
            }
        }
        let full = self.repo.to_string();
        let mut stale = Vec::new();
        for (rival, number, status) in rivals {
            match status {
                Status::Landed | Status::Reverted => return Ok(false),
                Status::Closed if merged.is_none() => continue,
                Status::Open | Status::Closed => {}
            }
            let pr = self.source.pull(&full, number)?;
            // A merge in the same second could be either side: it may have.
            let first = pr.is_merged()
                && pr.targets_trunk()
                && merged.is_none_or(|at| pr.merged_at.as_deref().is_none_or(|m| m <= at));
            let open = !held_open
                && match merged {
                    Some(at) => open_at(&pr, &self.source.timeline(&full, number)?, at),
                    None => pr.state == "open",
                };
            if first || open {
                return Ok(false);
            }
            if status == Status::Open {
                stale.push((rival, number, pr.state == "open"));
            }
        }
        if held_open {
            return Ok(true);
        }
        for (rival, number, open) in stale {
            if open {
                // Closed when this one merged, it reopened since, too late
                // to stand in its way: read then, its reopening would have
                // been refused.
                self.record(Body::Close { change: rival })?;
            } else {
                let (source, config, repo) = (self.source, self.config, self.repo);
                self.recorded += pull(self.store, source, config, repo, number)?.recorded;
            }
        }
        match self.record(Body::Reopen { change }) {
            Err(IngestError::Store(StoreError::Invalid(Invalid::AlreadyUndone { .. }))) => {
                Ok(false)
            }
            got => got.map(|()| true),
        }
    }
}

/// When the PR's base branch was last changed, if it ever was.
fn retargeted(timeline: &[Event]) -> Option<String> {
    timeline
        .iter()
        .filter(|e| e.event.as_deref() == Some("base_ref_changed"))
        .filter_map(|e| e.created_at.clone())
        .max()
}

/// Whether a PR may have been open at `at`, by its timeline: opened by then,
/// and reopened since it last closed before then, or never closed. GitHub
/// gives times to the second, so a turn in that second, or one it gives no
/// time for, could be either side, and it may have been.
fn open_at(pr: &PullRequest, timeline: &[Event], at: &str) -> bool {
    if pr.created_at.as_deref().is_some_and(|c| c > at) {
        return false;
    }
    let mut last: Option<(&str, bool)> = None;
    for e in timeline {
        let open = match e.event.as_deref() {
            Some("closed") => false,
            Some("reopened") => true,
            _ => continue,
        };
        let Some(t) = e.created_at.as_deref().filter(|&t| t != at) else {
            return true;
        };
        if t < at && last.is_none_or(|(l, _)| t >= l) {
            last = Some((t, open));
        }
    }
    last.is_none_or(|(_, open)| open)
}

/// What ingest reads about a PR besides the PR itself: its [`Results`],
/// and its timeline, read after them so that every retarget before any of
/// them is in it.
pub(crate) struct Read {
    timeline: Vec<Event>,
    results: Results,
}

/// A PR's check runs, statuses and reviews, read by its number and its
/// head: right before it's recorded, or by a sync before it takes the
/// ledger's lock ([`gather`]).
struct Results {
    check_runs: Vec<CheckRun>,
    statuses: Vec<CommitStatus>,
    reviews: Vec<Review>,
    comments: Vec<Comment>,
}

impl Results {
    fn of(source: &dyn Source, repo: &str, pr: &PullRequest) -> Result<Self, IngestError> {
        let head = commit(&pr.head.sha)?;
        Ok(Self {
            check_runs: source.check_runs(repo, head.as_str())?,
            statuses: source.statuses(repo, head.as_str())?,
            reviews: source.reviews(repo, pr.number)?,
            comments: source.comments(repo, pr.number)?,
        })
    }
}

impl Read {
    pub(crate) fn of(
        source: &dyn Source,
        repo: &str,
        pr: &PullRequest,
    ) -> Result<Self, IngestError> {
        let results = Results::of(source, repo, pr)?;
        Self::after(source, repo, pr, results)
    }

    /// `results` read earlier, with the PR's timeline as it is now: a
    /// result from before a retarget made since is left out by it.
    fn after(
        source: &dyn Source,
        repo: &str,
        pr: &PullRequest,
        results: Results,
    ) -> Result<Self, IngestError> {
        Ok(Self {
            timeline: source.timeline(repo, pr.number)?,
            results,
        })
    }
}

pub(crate) fn record(
    store: &mut Store,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    pr: &PullRequest,
    base: CommitId,
    read: Read,
) -> Result<Ingested, IngestError> {
    record_with_submission(store, source, config, repo, pr, base, read, &[])
}

#[allow(clippy::too_many_arguments)]
fn record_with_submission(
    store: &mut Store,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    pr: &PullRequest,
    base: CommitId,
    read: Read,
    submissions: &[Submission],
) -> Result<Ingested, IngestError> {
    let Read {
        timeline,
        results:
            Results {
                check_runs,
                statuses,
                reviews,
                comments,
            },
    } = read;
    let mut w = Writer {
        store,
        recorded: 0,
        source,
        config,
        repo,
    };
    let body = pr.body.clone().unwrap_or_default();
    // `cn undo` marks what its PR reverts, so the PR is read as an undo
    // whatever reads it first. A fork's branch is anyone's to name.
    let marked = own_head(pr, repo)
        .then(|| Undo::read(&pr.head.name, &body))
        .flatten();
    // A legacy, blank or malformed marker must never turn an undo into an
    // ordinary PR that could evade the undo landing rules. Recorded undos
    // already hold their immutable record; a new one needs a marker that
    // reads and a reason before any ops.
    let held = w
        .store
        .ledger()
        .by_pr(repo, pr.number)
        .and_then(|c| c.undo.as_ref());
    let recorded = held.is_some();
    let held_reason = held.and_then(|u| u.reason.clone());
    let undo = match &marked {
        None => None,
        Some(_) if recorded => None,
        Some(Err(what)) => return Err(IngestError::Undo(Refusal::Marker(what.clone()))),
        Some(Ok(marker)) => {
            conary_core::op::undo_reason(&marker.reason)
                .map_err(|_| IngestError::Undo(Refusal::Reason))?;
            Some(marker.clone())
        }
    };
    // Who wrote it and what for are the author's words, not the marker's
    // nor its reason's.
    let said = match &marked {
        None => body.clone(),
        Some(m) => {
            let reasons: Vec<&str> = held_reason
                .as_deref()
                .into_iter()
                .chain(m.as_ref().ok().map(|m| m.reason.as_str()))
                .collect();
            Undo::without(&body, &reasons)
        }
    };

    let change = match w.store.ledger().by_pr(repo, pr.number) {
        Some(c) => c.id,
        None => {
            let change = ChangeId::new().map_err(|e| IngestError::Random(e.to_string()))?;
            w.record(Body::Observe {
                change,
                repo: repo.clone(),
                pr: pr.number,
                author: actor(pr, &said),
            })?;
            change
        }
    };
    w.record(Body::Intent {
        change,
        summary: pr.title.clone(),
        body: body.clone(),
        task: task(repo, &said),
    })?;

    let head = commit(&pr.head.sha)?;
    let revision = RevisionId::new(&base, &head);
    w.record(Body::Revision {
        change,
        base: base.clone(),
        head: head.clone(),
    })?;
    if let Some(marker) = undo {
        w.undo(change, marker)?;
    }

    // Results are read by head, and a head keeps its results when the PR is
    // retargeted, so they're bound to this revision only when they came
    // after the last retarget and aren't bound to another revision of this
    // head already. One whose revision can't be told is left out.
    let since = retargeted(&timeline);
    let current = |at: Option<&str>| since.as_deref().is_none_or(|s| at.is_some_and(|t| t >= s));
    let mut evidence = Vec::new();
    for run in check_runs {
        // Started after the retarget, so it can't have run on the old base.
        if current(run.started_at.as_deref()) {
            evidence.extend(run_result(&run).map(|f| f.evidence(change, revision)));
        }
    }
    // Newest first from GitHub; recorded in the order they happened.
    for status in statuses.iter().rev() {
        if config.is_check(&status.context) && current(status.created_at.as_deref()) {
            evidence.extend(status_result(status).map(|f| f.evidence(change, revision)));
        }
    }
    // Newest first: the steward's latest word on this head since the last
    // retarget and before it merged, so a merge it hadn't settled yet (an
    // administrator's) stays a bypass whatever it says after. An open PR's is
    // its latest, which the train lands on.
    let before_merge = |at: Option<&str>| match pr.merged_at.as_deref() {
        Some(m) => at.is_some_and(|t| t <= m),
        None => !pr.is_merged(),
    };
    let mut settled = statuses
        .iter()
        .filter(|s| config.settles(s))
        .filter(|s| before_merge(s.created_at.as_deref()))
        .find(|s| current(s.created_at.as_deref()))
        .filter(|s| s.state == "success")
        .and_then(|s| s.creator.as_ref())
        .map(|u| Authority::Status {
            login: u.login.clone(),
            id: Some(u.id),
        });
    if settled.is_none() {
        settled = submission::authority(
            source,
            config,
            repo,
            pr,
            &statuses,
            since.as_deref(),
            submissions,
        )?;
    }
    for review in &reviews {
        if current(review.submitted_at.as_deref()) {
            evidence.extend(review_marker(config, pr, change, revision, review));
        }
    }
    evidence.extend(reviewer(
        config,
        pr,
        change,
        revision,
        &reviews,
        &comments,
        since.as_deref(),
    )?);
    for body in evidence {
        let c = w.store.ledger().change(change).expect("observed above");
        if !bound_elsewhere(c, revision, &head, &body) {
            w.record(body)?;
        }
    }

    let status = w
        .store
        .ledger()
        .change(change)
        .map(|c| c.status())
        .expect("observed above");
    let is_settled = settled.is_some();
    if pr.is_merged() {
        merged(&mut w, source, repo, pr, change, revision, status, settled)?;
    } else {
        match (pr.state.as_str(), status) {
            ("closed", Status::Open) => w.record(Body::Close { change })?,
            ("open", Status::Closed) => _ = w.make_way(change, None)?,
            _ => {}
        }
    }

    Ok(Ingested {
        change,
        pr: pr.number,
        revision,
        recorded: w.recorded,
        settled: is_settled,
    })
}

/// Whether a result is already bound to another revision with the same head:
/// a PR's earlier base, before it was retargeted or its base branch rewritten.
fn bound_elsewhere(c: &Change, revision: RevisionId, head: &CommitId, body: &Body) -> bool {
    let Body::Evidence {
        kind,
        check,
        result,
        source,
        ..
    } = body
    else {
        return false;
    };
    c.evidence.iter().any(|e| {
        e.revision != revision
            && c.revision(e.revision).is_some_and(|r| &r.head == head)
            && (&e.kind, &e.check, &e.result, &e.source) == (kind, check, result, source)
    })
}

/// A merged PR landed only if the steward settled its head and the trunk
/// commit is this PR's own merge: the ruleset holds every merge into trunk to
/// the steward's status, and a merge, squash or rebase always makes a commit
/// of its own. A merge commit is one when its second parent is the PR's
/// head and GitHub made and signed it: a local merge of the same head,
/// pushed, has the same shape. A squash or rebase is one when GitHub links
/// it to the PR, which it doesn't for commits made locally. (GitHub doesn't
/// sign a rebase's commits as itself, so a signature can't be asked of all
/// three.) GitHub shows a PR merged a moment before it links the squash or
/// rebase to it, and only its own merge leaves a PR merged at a commit of
/// one parent that isn't its head (a push that merges it is its head), so
/// until that commit is linked to some PR nothing is recorded: the next read
/// records it. Merged into another branch, it closed without
/// landing on trunk; its commits land with that branch. Brought onto trunk
/// by another PR's merge, it closed, and that PR records the movement. Anything
/// else that put it on trunk, an admin's bypass or a push straight to trunk,
/// moved trunk outside a landing: that's recorded as a violation, from a
/// trunk before GitHub doesn't say, and the change closes. So is the merge
/// of an undo with another undo of what it reverts in its way
/// ([`Writer::make_way`]). None of it depends on which PR is read first.
#[allow(clippy::too_many_arguments)]
fn merged(
    w: &mut Writer,
    source: &dyn Source,
    repo: &Repo,
    pr: &PullRequest,
    change: ChangeId,
    revision: RevisionId,
    status: Status,
    settled: Option<Authority>,
) -> Result<(), IngestError> {
    if matches!(status, Status::Landed | Status::Reverted) {
        if w.store
            .ledger()
            .change(change)
            .and_then(|c| c.landing.as_ref())
            .is_some_and(|l| l.landed_at.is_none())
            && let Some(at) = pr.merged_at.as_deref()
        {
            w.record(Body::LandedAt {
                change,
                at: parse_merge_time(at)?,
            })?;
        }
        return Ok(());
    }
    let close = |w: &mut Writer| match status {
        Status::Open => w.record(Body::Close { change }),
        _ => Ok(()),
    };
    if !pr.targets_trunk() {
        return close(w);
    }
    let full = repo.to_string();
    let sha = pr
        .merge_commit_sha
        .as_deref()
        .ok_or_else(|| IngestError::Malformed("a merged PR with no merge commit".into()))?;
    let after = commit(sha)?;
    // Recorded as trunk moving outside Conary, it stays that: nothing that
    // happens since (another undo closing, the PR's text changing) makes it
    // a landing.
    let seen = w
        .store
        .ledger()
        .outside()
        .iter()
        .any(|o| &o.repo == repo && o.after == after);
    if seen {
        return close(w);
    }
    let landed = source.commit(&full, sha)?;
    let linked = source.commit_pulls(&full, sha)?;
    if sha != pr.head.sha && landed.parents.len() == 1 && linked.is_empty() {
        return Ok(());
    }
    let own = sha != pr.head.sha
        && match landed.parents.as_slice() {
            [_, merged] => merged.sha == pr.head.sha && landed.made_by_github(),
            [_] => linked.contains(&pr.number),
            _ => false,
        };
    if !own && linked.iter().any(|&n| n != pr.number) {
        return close(w);
    }
    if let (Some(by), true) = (settled, own) {
        let before = trunk_before(source, &full, pr.number, &landed)?;
        let at = pr
            .merged_at
            .as_deref()
            .ok_or_else(|| IngestError::Malformed("a merged PR with no merge time".into()))?;
        let landed_at = parse_merge_time(at)?;
        if w.make_way(change, Some(at))? {
            return w.record(Body::Land {
                change,
                revision,
                before,
                after,
                by,
                landed_at: Some(landed_at),
            });
        }
    }
    w.record(Body::Outside {
        repo: repo.clone(),
        before: None,
        after,
    })?;
    close(w)
}

/// GitHub merges at most 250 commits; a walk longer than this isn't a landing.
const MAX_LANDED: usize = 300;

/// Trunk just before the commits a landing made, `landed` on top. A merge commit's first
/// parent is. A squash or rebase lays the PR's commits on trunk in a line,
/// each linked to the PR, so trunk before is the first commit back that
/// isn't; counting the PR's own commits would miss the empty ones a rebase
/// drops.
fn trunk_before(
    source: &dyn Source,
    repo: &str,
    number: u64,
    landed: &Commit,
) -> Result<CommitId, IngestError> {
    let mut at = landed.clone();
    for _ in 0..MAX_LANDED {
        let parent = at.parents.first().ok_or_else(|| {
            IngestError::Malformed(format!("trunk commit {} with no parent", at.sha))
        })?;
        if landed.parents.len() > 1 || !source.commit_pulls(repo, &parent.sha)?.contains(&number) {
            return commit(&parent.sha);
        }
        at = source.commit(repo, &parent.sha)?;
    }
    Err(IngestError::Malformed(format!(
        "#{number} landing more than {MAX_LANDED} commits"
    )))
}

/// Whether the PR's head is a branch of `repo` itself, not a fork's.
pub(crate) fn own_head(pr: &PullRequest, repo: &Repo) -> bool {
    let name = pr.head.repo.as_ref().and_then(|r| r.full_name.as_deref());
    name.and_then(|n| n.parse::<Repo>().ok()).as_ref() == Some(repo)
}

static SESSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://claude\.ai/code/session_\w+").unwrap());

/// An agent says which session it is by linking it in the PR body.
fn actor(pr: &PullRequest, body: &str) -> Actor {
    let session = SESSION.find(body).map(|m| m.as_str().to_owned());
    let kind = if pr.user.kind == "Bot" {
        ActorKind::Bot
    } else if session.is_some() {
        ActorKind::Agent
    } else {
        ActorKind::Person
    };
    Actor {
        kind,
        login: pr.user.login.clone(),
        id: Some(pr.user.id),
        session,
    }
}

static TASK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?|refs?)\s+([\w.-]+/[\w.-]+)?#(\d+)\b",
    )
    .unwrap()
});

static THREAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://claude\.ai/code/project/\w+\?thread=\w+").unwrap());

/// What the work came from: the first issue the body closes or refers to,
/// as `owner/name#N`, or else the project thread it links. A bare `#N` is
/// the PR's own repository's, in its one spelling ([`Repo::canonical`]), so
/// callers that know the repository in two cases record one intent; one the
/// body names is kept as its author wrote it.
fn task(repo: &Repo, body: &str) -> Option<String> {
    if let Some(m) = TASK.captures(body) {
        let on = m
            .get(1)
            .map_or_else(|| repo.canonical(), |r| r.as_str().to_owned());
        return Some(format!("{on}#{}", &m[2]));
    }
    THREAD.find(body).map(|m| m.as_str().to_owned())
}

/// One CI result on a commit, as GitHub reports it: its check, its result
/// and what produced it.
pub(crate) struct Found {
    pub check: String,
    pub result: Outcome,
    pub source: String,
}

impl Found {
    fn evidence(self, change: ChangeId, revision: RevisionId) -> Body {
        Body::Evidence {
            change,
            revision,
            kind: CheckKind::Ci,
            check: self.check,
            result: self.result,
            source: self.source,
            attest: None,
        }
    }
}

pub(crate) fn run_result(run: &CheckRun) -> Option<Found> {
    if run.status != "completed" {
        return None;
    }
    let result = match run.conclusion.as_deref()? {
        "success" => Outcome::Pass,
        "failure" => Outcome::Fail,
        "timed_out" | "cancelled" | "startup_failure" | "stale" => Outcome::Error,
        // Neutral, skipped, action_required: no result about the change.
        _ => return None,
    };
    Some(Found {
        check: run.name.clone(),
        result,
        source: run
            .html_url
            .clone()
            .unwrap_or_else(|| format!("check run {}", run.name)),
    })
}

pub(crate) fn status_result(status: &CommitStatus) -> Option<Found> {
    let result = match status.state.as_str() {
        "success" => Outcome::Pass,
        "failure" => Outcome::Fail,
        "error" => Outcome::Error,
        _ => return None,
    };
    Some(Found {
        check: status.context.clone(),
        result,
        source: status
            .target_url
            .clone()
            .unwrap_or_else(|| format!("status {}", status.context)),
    })
}

mod review;
use review::{review_marker, reviewer};

#[cfg(test)]
mod tests;
