//! Undo on GitHub (burrow's `docs/CANON.md`): the PR that reverts a
//! landed change, opened and recorded in the ledger as its undo. The revert
//! is built the way the train builds a candidate, through GitHub's API
//! ([`Branches`]): a commit of the tree trunk had before the change landed,
//! made on its landing, reverts that landing and nothing after it; then
//! trunk is merged into its branch, as GitHub's "update branch" would.
//! Where later work on trunk built on what it reverts, that merge
//! conflicts, and the PR opens without it, conflicting with trunk, for a
//! job to resolve like any PR's conflict. By session or time, a repo's
//! changes take one PR: the newest one's revert is its base, and each older
//! one's revert is merged in after, as `git revert` would lay them.
//!
//! Every request requires a nonblank `reason`, checked before any ledger
//! refresh or GitHub call. It opens the PR body and is recorded permanently
//! on the undo operation, including when ingestion recovers an interrupted
//! request. Keep secrets, personal data and prompt text out of reasons.

use std::collections::{BTreeSet, HashMap};

use conary_core::ledger::{Change, Invalid};
use conary_core::op::{Asked, Body, Repo};
use conary_core::store::StoreError;
use conary_core::{ChangeId, Store};

use serde::{Deserialize, Serialize};

use crate::api::{ApiError, Pulls, Source};
use crate::branches::{BRANCHES, Branches, Merged};
use crate::ingest::{self, Config, IngestError};

/// The writes undo needs beyond a repo's [`Branches`].
pub trait Reverts: Branches {
    /// Makes a commit of `tree` on `parent`, as the token's own: its sha.
    fn make_commit(
        &self,
        repo: &str,
        tree: &str,
        parent: &str,
        message: &str,
    ) -> Result<String, ApiError>;
    /// Opens a PR from the branch `head` onto `base`: its number.
    fn open_pull(
        &self,
        repo: &str,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<u64, ApiError>;
    /// Every PR from the repo's own branch `head`, open, closed or merged,
    /// whether the branch is there still or not: oldest first.
    fn pulls_from(&self, repo: &str, head: &str) -> Result<Vec<u64>, ApiError>;
}

/// Where the `attempt`th undo of `change` is made. A run that stops
/// before recording its undo leaves the next one the same name, so it
/// takes up what that one made; one recorded, and closed, moves the next
/// on to a fresh branch.
pub fn undo_branch(change: ChangeId, attempt: usize) -> String {
    format!("{BRANCHES}undo/{change}/{attempt}")
}

/// The change and attempt an [`undo_branch`] is named for.
fn attempt_of(branch: &str) -> Option<(ChangeId, usize)> {
    let rest = branch.strip_prefix(BRANCHES)?.strip_prefix("undo/")?;
    let (change, attempt) = rest.split_once('/')?;
    Some((change.parse().ok()?, attempt.parse().ok()?))
}

/// What an undo's PR reverts and what asked for it, on a line of its body
/// that `undo` writes, so ingest knows the PR for an undo whatever reads it
/// first. Only a PR from an [`undo_branch`] in the repo itself is read for
/// it: anyone can write a body, and a fork's branch is anyone's to name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Marker {
    pub reverts: Vec<ChangeId>,
    pub asked: Asked,
    // Historical markers lack this field. Keep recognizing them as undos;
    // ingestion requires a reason before recording any new undo from one.
    #[serde(default)]
    pub reason: String,
}

const MARKER: &str = "<!-- conary-undo: ";

impl Marker {
    pub(crate) fn line(&self) -> String {
        let json = serde_json::to_string(self).expect("a marker serializes");
        format!("{MARKER}{json} -->")
    }

    /// The marker of a PR from `branch` with `body`, if it's an undo's:
    /// `None` when the branch isn't an undo's or the body has no marker,
    /// and an error when it has one that can't be read (a reason that's
    /// null, not a string or given twice, say), so a malformed marker is
    /// never taken for an ordinary PR.
    pub(crate) fn read(branch: &str, body: &str) -> Option<Result<Self, String>> {
        attempt_of(branch)?;
        let line = body
            .lines()
            .rev()
            .find_map(|l| l.trim().strip_prefix(MARKER))?;
        let Some(json) = line.strip_suffix("-->") else {
            return Some(Err("an undo marker with no end".into()));
        };
        Some(
            serde_json::from_str(json.trim())
                .map_err(|e| format!("an undo marker that doesn't parse: {e}")),
        )
    }

    /// The body without its marker or the reason it opens with: what the
    /// PR's author says, not what it reverts, who asked for that or why. An
    /// actor's undo names its session in its marker, and its reason may
    /// name it too (or an issue), and neither makes that session the undo's
    /// author or that issue its task. `reasons` are the ones the body may
    /// open with: its marker's and the one recorded, when they read. Both
    /// are read the same way, line endings normalized and the whitespace
    /// around them dropped, so whitespace a reason opens with doesn't keep
    /// it from matching the trimmed body.
    pub(crate) fn without(body: &str, reasons: &[&str]) -> String {
        let body = body.replace("\r\n", "\n");
        let body = body.trim_start();
        let rest = reasons
            .iter()
            .map(|r| r.replace("\r\n", "\n"))
            .find_map(|r| {
                let r = r.trim();
                (!r.is_empty()).then(|| body.strip_prefix(r)).flatten()
            })
            .unwrap_or(body);
        rest.lines()
            .filter(|l| !l.trim().starts_with(MARKER))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Debug)]
pub enum UndoError {
    /// A new request needs a nonblank operational reason.
    Reason,
    Api(ApiError),
    Store(StoreError),
    Ingest(IngestError),
    /// The ledger has no such change.
    Unknown(ChangeId),
    /// It hasn't landed, so there's nothing on trunk to revert.
    NotLanded(ChangeId),
    /// Its undo has landed already: undoing that undo puts it back.
    Reverted {
        change: ChangeId,
        by: ChangeId,
    },
    /// Its undo landed, and `by` undid that, which put it back. A change
    /// takes one undo once one has landed, so undoing `by` reverts it again.
    UndoneUndo {
        change: ChangeId,
        undo: ChangeId,
        by: ChangeId,
    },
    /// The trunk branch isn't there.
    NoTrunk(String),
    /// Trunk already lacks what it brought: its revert would change nothing.
    Nothing(ChangeId),
    /// Nothing that landed is what was asked for.
    NoneLanded(Asked),
    /// A PR from the branch the undo is made on isn't an undo: its body
    /// has lost its marker.
    Taken {
        branch: String,
        pr: u64,
    },
    /// The ledger holds no change of the repo, so nothing there is its to
    /// undo.
    Unkept(Repo),
    /// Refused before opening or moving a revert PR (e.g. a flow pause).
    Refused(String),
}

impl UndoError {
    /// Whether the ledger refused what was asked, as things stand: asked
    /// again, it refuses again until they change. The rest are what
    /// stopped a run, GitHub's errors or the store's.
    pub fn refused(&self) -> bool {
        !matches!(self, Self::Api(_) | Self::Store(_) | Self::Ingest(_))
    }
}

impl std::fmt::Display for UndoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reason => f.write_str("an undo requires a nonblank reason"),
            Self::Api(e) => e.fmt(f),
            Self::Store(e) => e.fmt(f),
            Self::Ingest(e) => e.fmt(f),
            Self::Unknown(id) => write!(f, "change {id} isn't in the ledger"),
            Self::NotLanded(id) => write!(f, "change {id} hasn't landed"),
            Self::Reverted { change, by } => write!(
                f,
                "change {change} is reverted already, by {by}: undo that to put it back"
            ),
            Self::UndoneUndo { change, undo, by } => write!(
                f,
                "change {change}'s undo {undo} landed and {by} undid it: undo {by} to revert it again"
            ),
            Self::NoTrunk(name) => write!(f, "no trunk branch {name}"),
            Self::Nothing(id) => write!(
                f,
                "trunk already lacks what change {id} brought, so reverting it changes nothing"
            ),
            Self::NoneLanded(Asked::Actor { session }) => {
                write!(f, "session {session} has landed nothing to undo")
            }
            Self::NoneLanded(Asked::Since { since }) => {
                write!(f, "nothing to undo has landed since {}", time(*since))
            }
            Self::NoneLanded(Asked::Change) => write!(f, "nothing to undo"),
            Self::Taken { branch, pr } => write!(
                f,
                "#{pr}, from {branch}, has no undo marker in its body: put it back or close #{pr}"
            ),
            Self::Unkept(repo) => write!(f, "the ledger keeps no change of {repo}"),
            Self::Refused(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for UndoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Api(e) => Some(e),
            Self::Ingest(e) => Some(e),
            _ => None,
        }
    }
}

impl From<ApiError> for UndoError {
    fn from(e: ApiError) -> Self {
        Self::Api(e)
    }
}

impl From<StoreError> for UndoError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<IngestError> for UndoError {
    fn from(e: IngestError) -> Self {
        Self::Ingest(e)
    }
}

/// How the undo's PR came to be open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// Opened now, and whether it conflicts with trunk as it is.
    Opened { conflicts: bool },
    /// Open already, from an earlier run.
    Found,
}

/// The undo, open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undone {
    /// The undo's own change, and its PR.
    pub change: ChangeId,
    pub pr: u64,
    /// What it reverts, newest first.
    pub reverts: Vec<ChangeId>,
    /// What was asked for and its revert couldn't take, newest first: its
    /// revert conflicts with the others'. Each is left for an undo of its own.
    pub left: Vec<ChangeId>,
    pub how: How,
    /// Ops written; 0 when the ledger already held everything.
    pub recorded: usize,
}

/// The undos of what a session or a time asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Undid {
    pub undos: Vec<Undone>,
    /// What was asked for and trunk already lacks, newest first: its revert
    /// changes nothing, so no undo takes it.
    pub gone: Vec<ChangeId>,
}

/// A run that stopped: the undos it had found or opened by then, the PR it
/// opened and stopped before recording, if it got that far, and why it
/// stopped. Run again, it finds them rather than open more.
#[derive(Debug)]
pub struct Stopped {
    pub done: Box<Undid>,
    pub unrecorded: Option<Unrecorded>,
    pub error: Box<UndoError>,
}

/// An undo's PR, opened, that the run stopped before recording: the next
/// run reads it from its branch and records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unrecorded {
    pub repo: Repo,
    pub pr: u64,
}

impl Unrecorded {
    pub fn url(&self) -> String {
        format!("https://github.com/{}/pull/{}", self.repo, self.pr)
    }
}

impl Stopped {
    /// Whether it did nothing because the ledger refused what was asked
    /// ([`UndoError::refused`]): it found no undo and opened none.
    pub fn refused(&self) -> bool {
        self.done.undos.is_empty() && self.unrecorded.is_none() && self.error.refused()
    }

    /// The same stop, after `undos` and `gone` from earlier in the run.
    fn after(mut self, undos: Vec<Undone>, gone: Vec<ChangeId>) -> Self {
        self.done.undos.splice(0..0, undos);
        self.done.gone.splice(0..0, gone);
        self
    }
}

impl From<UndoError> for Stopped {
    fn from(error: UndoError) -> Self {
        Self {
            done: Box::default(),
            unrecorded: None,
            error: Box::new(error),
        }
    }
}

impl From<ApiError> for Stopped {
    fn from(e: ApiError) -> Self {
        UndoError::from(e).into()
    }
}

impl From<StoreError> for Stopped {
    fn from(e: StoreError) -> Self {
        UndoError::from(e).into()
    }
}

impl From<IngestError> for Stopped {
    fn from(e: IngestError) -> Self {
        UndoError::from(e).into()
    }
}

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for Stopped {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Opens the PR that reverts `change`'s landing, and records it as its
/// undo. It reads the change's undos as GitHub has them first,
/// so run again, it finds the undo it opened rather than open another.
pub fn undo(
    store: &mut Store,
    forge: &dyn Reverts,
    source: &dyn Source,
    config: &Config,
    change: ChangeId,
    reason: &str,
) -> Result<Undone, Stopped> {
    undo_if(store, forge, source, config, change, reason, |_| {
        Ok::<_, std::convert::Infallible>(())
    })
}

/// Like [`undo`], checking `check` before reading GitHub, again right before
/// creating branches or commits, and once more right before opening the PR.
pub fn undo_if<E: std::fmt::Display>(
    store: &mut Store,
    forge: &dyn Reverts,
    source: &dyn Source,
    config: &Config,
    change: ChangeId,
    reason: &str,
    mut check: impl FnMut(&Repo) -> Result<(), E>,
) -> Result<Undone, Stopped> {
    let reason = conary_core::op::undo_reason(reason).map_err(|_| UndoError::Reason)?;
    let repo = store
        .ledger()
        .change(change)
        .ok_or(UndoError::Unknown(change))?
        .repo
        .clone();
    if let Err(e) = check(&repo) {
        return Err(UndoError::Refused(e.to_string()).into());
    }
    let (stray_ops, merged_at_by_pr) = strays(store, source, config, &repo)?;
    let recorded = stray_ops + refresh(store, source, config, change)?;
    let ledger = store.ledger();
    let x = ledger.change(change).expect("in the ledger");
    if x.landing.is_none() {
        return Err(UndoError::NotLanded(change).into());
    }
    if let Some(by) = x.reverted_by {
        return Err(UndoError::Reverted { change, by }.into());
    }
    if let Some(found) = found(ledger, change, recorded)? {
        return Ok(found);
    }
    let mut check = |r: &Repo| check(r).map_err(|e| e.to_string());
    let mut got = open(
        store,
        forge,
        source,
        config,
        &repo,
        &[change],
        &Asked::Change,
        &reason,
        &merged_at_by_pr,
        &mut Vec::new(),
        &mut check,
    )?
    .ok_or(UndoError::Nothing(change))?;
    got.recorded += recorded;
    Ok(got)
}

/// Opens one PR in each repo that reverts every change `session` landed
/// there with a net effect still on trunk, newest first, and records it as
/// their undo. Run again, it finds those, and opens one only for what's landed
/// since or was left out.
pub fn undo_actor(
    store: &mut Store,
    forge: &dyn Reverts,
    source: &dyn Source,
    config: &Config,
    session: &str,
    reason: &str,
) -> Result<Undid, Stopped> {
    undo_actor_if(store, forge, source, config, session, reason, |_| {
        Ok::<_, std::convert::Infallible>(())
    })
}

/// Like [`undo_actor`], rechecking `check` for each repository right before
/// opening or updating its undo PR.
pub fn undo_actor_if<E: std::fmt::Display>(
    store: &mut Store,
    forge: &dyn Reverts,
    source: &dyn Source,
    config: &Config,
    session: &str,
    reason: &str,
    mut check: impl FnMut(&Repo) -> Result<(), E>,
) -> Result<Undid, Stopped> {
    let reason = conary_core::op::undo_reason(reason).map_err(|_| UndoError::Reason)?;
    let asked = Asked::Actor {
        session: session.to_owned(),
    };
    let by = |c: &Change| c.author.session.as_deref() == Some(session);
    let mut repos: Vec<Repo> = store
        .ledger()
        .changes()
        .filter(|c| by(c))
        .map(|c| c.repo.clone())
        .collect();
    repos.sort();
    repos.dedup();
    let mut got = Undid {
        undos: Vec::new(),
        gone: Vec::new(),
    };
    let mut check = |r: &Repo| check(r).map_err(|e| e.to_string());
    for repo in repos {
        if let Err(msg) = check(&repo) {
            return Err(Stopped::from(UndoError::Refused(msg)).after(got.undos, got.gone));
        }
        match group(
            store, forge, source, config, &repo, &asked, &reason, &mut check,
        ) {
            Ok(one) => {
                got.undos.extend(one.undos);
                got.gone.extend(one.gone);
            }
            Err(stopped) => return Err(stopped.after(got.undos, got.gone)),
        }
    }
    if got.undos.is_empty() && got.gone.is_empty() {
        return Err(UndoError::NoneLanded(asked).into());
    }
    Ok(got)
}

/// Opens the PR that reverts everything that landed on `repo`'s trunk
/// after `since` (milliseconds since the Unix epoch, by merge time) with a
/// net effect since then, newest first in trunk order, and records it as their
/// undo. Run again, it finds that, and opens another only for what's landed
/// since or was left out.
pub fn undo_since(
    store: &mut Store,
    forge: &dyn Reverts,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    since: i64,
    reason: &str,
) -> Result<Undid, Stopped> {
    undo_since_if(store, forge, source, config, repo, since, reason, |_| {
        Ok::<_, std::convert::Infallible>(())
    })
}

/// Like [`undo_since`], checking `check` before reading GitHub, again right
/// before creating branches or commits, and once more right before opening
/// the PR.
#[allow(clippy::too_many_arguments)]
pub fn undo_since_if<E: std::fmt::Display>(
    store: &mut Store,
    forge: &dyn Reverts,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    since: i64,
    reason: &str,
    mut check: impl FnMut(&Repo) -> Result<(), E>,
) -> Result<Undid, Stopped> {
    let reason = conary_core::op::undo_reason(reason).map_err(|_| UndoError::Reason)?;
    if !store.ledger().changes().any(|c| &c.repo == repo) {
        return Err(UndoError::Unkept(repo.clone()).into());
    }
    if let Err(e) = check(repo) {
        return Err(UndoError::Refused(e.to_string()).into());
    }
    let asked = Asked::Since { since };
    let mut check = |r: &Repo| check(r).map_err(|e| e.to_string());
    let got = group(
        store, forge, source, config, repo, &asked, &reason, &mut check,
    )?;
    if got.undos.is_empty() && got.gone.is_empty() {
        return Err(UndoError::NoneLanded(asked).into());
    }
    Ok(got)
}

/// The undos of `repo`'s landed changes that `asked` names: the ones open
/// already, found, and one opened for those that have none, ordered newest
/// first by trunk's real landing order and taking each original change and its
/// undo chain together.
#[allow(clippy::too_many_arguments)]
fn group(
    store: &mut Store,
    forge: &dyn Reverts,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    asked: &Asked,
    reason: &str,
    check: &mut dyn FnMut(&Repo) -> Result<(), String>,
) -> Result<Undid, Stopped> {
    let (mut recorded, merged_at_by_pr) = strays(store, source, config, repo)?;
    let initial_times = order::landing_times(store.ledger(), repo, &merged_at_by_pr);
    let (roots, unlanded_undos) =
        order::refresh_targets(store.ledger(), repo, asked, &initial_times);
    let mut seen = BTreeSet::new();
    for (id, pr) in unlanded_undos {
        recorded += ingest::pull(store, source, config, repo, pr)?.recorded;
        recorded += refresh_tree(store, source, config, repo, id, &mut seen)?;
    }
    for id in roots {
        recorded += refresh_tree(store, source, config, repo, id, &mut seen)?;
    }
    let times = order::landing_times(store.ledger(), repo, &merged_at_by_pr);
    let picked = order::select_newest_first(store.ledger(), source, repo, asked, &times)?;
    let mut got: Vec<Undone> = Vec::new();
    let mut todo = Vec::new();
    for id in picked {
        match found(store.ledger(), id, 0) {
            Ok(Some(f)) => {
                if !got.iter().any(|g| g.change == f.change) {
                    got.push(f);
                }
            }
            Ok(None) => todo.push(id),
            // Its undo landed and was undone: undoing that is what reverts it.
            Err(UndoError::UndoneUndo { .. }) => {}
            Err(e) => return Err(Stopped::from(e).after(got, Vec::new())),
        }
    }
    let mut gone = Vec::new();
    if !todo.is_empty() {
        match open(
            store,
            forge,
            source,
            config,
            repo,
            &todo,
            asked,
            reason,
            &merged_at_by_pr,
            &mut gone,
            check,
        ) {
            Ok(Some(opened)) => got.push(opened),
            Ok(None) => {}
            // What it found is told all the same.
            Err(stopped) => return Err(stopped.after(got, gone)),
        }
    }
    if let Some(first) = got.first_mut() {
        first.recorded += recorded;
    }
    Ok(Undid { undos: got, gone })
}

/// The undo of `change` that's open, if any. One landed and undone in turn
/// is an error: undoing that undo is what reverts it again.
fn found(
    ledger: &conary_core::ledger::Ledger,
    change: ChangeId,
    recorded: usize,
) -> Result<Option<Undone>, UndoError> {
    // The ledger takes one undo at a time, and once one has landed it's the
    // only one. Since this change isn't reverted, its undo is open still, or
    // landed and undone in turn.
    let Some(u) = ledger.undo_of(change).and_then(|u| ledger.change(u)) else {
        return Ok(None);
    };
    if let Some(by) = u.reverted_by {
        return Err(UndoError::UndoneUndo {
            change,
            undo: u.id,
            by,
        });
    }
    Ok(Some(Undone {
        change: u.id,
        pr: u.pr,
        reverts: u
            .undo
            .as_ref()
            .map(|d| d.reverts.clone())
            .unwrap_or_default(),
        left: Vec::new(),
        how: How::Found,
        recorded,
    }))
}

/// Opens the PR that reverts `changes`, newest first, as trunk is now, and
/// records it as their undo, asked by `asked`. The newest one whose revert
/// changes trunk is the branch's base, trunk merged in; each older one's is
/// merged in after, so what landed between them stays. One whose revert
/// changes nothing, trunk lacking what it brought already, goes to `gone`;
/// one whose revert conflicts is left out, for an undo of its own. None
/// when there's nothing to revert.
#[allow(clippy::too_many_arguments)]
fn open(
    store: &mut Store,
    forge: &dyn Reverts,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    changes: &[ChangeId],
    asked: &Asked,
    reason: &str,
    merged_at_by_pr: &HashMap<u64, i64>,
    gone: &mut Vec<ChangeId>,
    check: &mut dyn FnMut(&Repo) -> Result<(), String>,
) -> Result<Option<Undone>, Stopped> {
    let from = gone.len();
    let full = repo.to_string();
    let trunk_name = forge.default_branch(&full)?;
    let trunk = forge
        .branch(&full, &trunk_name)?
        .ok_or_else(|| UndoError::NoTrunk(trunk_name.clone()))?;
    let trunk_tree = forge.tree(&full, &trunk)?;
    if let Err(msg) = check(repo) {
        return Err(UndoError::Refused(msg).into());
    }
    let ledger = store.ledger();
    let revert = |x: &Change| -> Result<String, UndoError> {
        let landing = x.landing.as_ref().expect("picked as landed");
        let before = forge.tree(&full, landing.before.as_str())?;
        let message = format!(
            "{}\n\nThis reverts {}, #{}'s landing.",
            title(x),
            landing.after,
            x.pr
        );
        Ok(forge.make_commit(&full, &before, landing.after.as_str(), &message)?)
    };

    let mut rest = changes.iter().copied();
    let (newest, branch, mut at, conflicts) = loop {
        let Some(id) = rest.next() else {
            return Ok(None);
        };
        let x = ledger.change(id).expect("picked from the ledger");
        let branch = undo_branch(id, x.undone_by.len() + 1);
        afresh(forge, &full, &branch)?;
        let made = revert(x)?;
        forge.create_branch(&full, &branch, &made)?;
        let message = format!("Merge {trunk_name} into {branch}");
        let tree = match forge.merge(&full, &branch, &trunk, &message)? {
            Merged::Commit { tree, .. } => Some(tree),
            Merged::Already => Some(forge.tree(&full, &made)?),
            Merged::Conflict => None,
        };
        match tree {
            Some(tree) if tree == trunk_tree => {
                forge.delete_branch(&full, &branch)?;
                gone.push(id);
            }
            Some(tree) => break (x, branch, tree, false),
            None => break (x, branch, forge.tree(&full, &made)?, true),
        }
    };
    let (mut reverts, mut left) = (vec![newest.id], Vec::new());
    for id in rest {
        let x = ledger.change(id).expect("picked from the ledger");
        let message = format!("Revert #{} onto {branch}", x.pr);
        match forge.merge(&full, &branch, &revert(x)?, &message)? {
            Merged::Commit { tree, .. } if tree != at => {
                reverts.push(id);
                at = tree;
            }
            Merged::Commit { .. } | Merged::Already => gone.push(id),
            Merged::Conflict => left.push(id),
        }
    }
    if at == trunk_tree {
        // Together they change nothing, whether or not trunk merged into
        // the first; what conflicted with them is reverted on its own.
        forge.delete_branch(&full, &branch)?;
        gone.extend(reverts);
        return open(
            store,
            forge,
            source,
            config,
            repo,
            &left,
            asked,
            reason,
            merged_at_by_pr,
            gone,
            check,
        );
    }
    let x: Vec<&Change> = reverts
        .iter()
        .map(|id| ledger.change(*id).expect("picked"))
        .collect();
    let named = |ids: &[ChangeId]| -> Vec<&Change> {
        ids.iter()
            .map(|id| ledger.change(*id).expect("picked"))
            .collect()
    };
    let title = match asked {
        Asked::Change => title(newest),
        Asked::Actor { session } => {
            format!("undo: revert {} from session {session}", count(x.len()))
        }
        Asked::Since { since } => format!("undo: revert {} since {}", count(x.len()), time(*since)),
    };
    let marker = Marker {
        reverts: reverts.clone(),
        asked: asked.clone(),
        reason: reason.to_owned(),
    };
    let body = body(
        &x,
        &named(&left),
        &named(&gone[from..]),
        &trunk_name,
        conflicts,
        &marker,
    );
    if let Err(msg) = check(repo) {
        let _ = forge.delete_branch(&full, &branch);
        return Err(UndoError::Refused(msg).into());
    }
    let pr = forge.open_pull(&full, &branch, &trunk_name, &title, &body)?;
    let (undo, recorded) = record(store, source, config, repo, pr, &marker, merged_at_by_pr)
        .map_err(|error| Stopped {
            unrecorded: Some(Unrecorded {
                repo: repo.clone(),
                pr,
            }),
            ..error.into()
        })?;
    Ok(Some(Undone {
        change: undo,
        pr,
        reverts,
        left,
        how: How::Opened { conflicts },
        recorded,
    }))
}

/// Clears `branch` for the undo to be made on afresh. One that's there is
/// a run's that stopped before its PR, made of the reverts it chose then,
/// which needn't be these. A PR from it would be read as its undo already,
/// from its marker, so one that isn't keeps its branch.
fn afresh(forge: &dyn Reverts, full: &str, branch: &str) -> Result<(), UndoError> {
    if forge.branch(full, branch)?.is_none() {
        return Ok(());
    }
    if let Some(&pr) = forge.pulls_from(full, branch)?.first() {
        return Err(UndoError::Taken {
            branch: branch.to_owned(),
            pr,
        });
    }
    Ok(forge.delete_branch(full, branch)?)
}

fn count(n: usize) -> String {
    if n == 1 {
        "1 change".into()
    } else {
        format!("{n} changes")
    }
}

/// Milliseconds since the Unix epoch as a UTC time, to the second.
fn time(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, s) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

/// Brings the ledger up to what GitHub holds of `change`'s undos, so what
/// `undo` does next is decided on them as they are now. Whether the change
/// is reverted turns on each of its undos and, an undo of an undo putting
/// it back, on theirs in turn, so each one down the tree is read again,
/// closed ones too (a closed PR can reopen). What a run that stopped before
/// recording its undo left is [`strays`]'. Ops written.
fn refresh(
    store: &mut Store,
    source: &dyn Source,
    config: &Config,
    change: ChangeId,
) -> Result<usize, UndoError> {
    let repo = store
        .ledger()
        .change(change)
        .ok_or(UndoError::Unknown(change))?
        .repo
        .clone();
    refresh_tree(store, source, config, &repo, change, &mut BTreeSet::new())
}

fn refresh_tree(
    store: &mut Store,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    change: ChangeId,
    seen: &mut BTreeSet<ChangeId>,
) -> Result<usize, UndoError> {
    let mut recorded = 0;
    let mut todo = vec![change];
    // The ledger refuses a cycle of undos, so this is a tree.
    while let Some(id) = todo.pop() {
        if !seen.insert(id) {
            continue;
        }
        let ledger = store.ledger();
        let held: Vec<u64> = ledger
            .change(id)
            .expect("in the ledger")
            .undone_by
            .iter()
            .map(|u| ledger.change(*u).expect("in the ledger").pr)
            .collect();
        for pr in held {
            recorded += ingest::pull(store, source, config, repo, pr)?.recorded;
        }
        todo.extend(
            store
                .ledger()
                .change(id)
                .expect("in the ledger")
                .undone_by
                .iter(),
        );
    }
    Ok(recorded)
}

/// Records every undo a run that stopped before recording it opened in
/// `repo`: each PR from one of the repo's own undo branches the ledger
/// doesn't hold as an undo yet, open, closed or merged, its branch there
/// still or not. A group's PR is on its newest change's branch, so this is
/// how each of the others it reverts finds it. Also returns GitHub's parsed
/// merge times (`pr -> ms`) from the same PR list so historical landings
/// without a recorded merge time don't cost extra API calls.
fn strays(
    store: &mut Store,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
) -> Result<(usize, HashMap<u64, i64>), UndoError> {
    let mut recorded = 0;
    let mut merged_at_by_pr = HashMap::new();
    for pr in source.pulls(&repo.to_string(), Pulls::All)? {
        if let Some(at) = pr
            .merged_at
            .as_deref()
            .and_then(|at| ingest::parse_merge_time(at).ok())
        {
            merged_at_by_pr.insert(pr.number, at);
        }
        let held = store
            .ledger()
            .by_pr(repo, pr.number)
            .is_some_and(|c| c.undo.is_some());
        if held || !ingest::own_head(&pr, repo) || attempt_of(&pr.head.name).is_none() {
            continue;
        }
        recorded += ingest::pull(store, source, config, repo, pr.number)?.recorded;
    }
    Ok((recorded, merged_at_by_pr))
}

/// Ingests the undo's PR, whose marker says what it reverts, and makes
/// sure it's recorded as their undo: its change, and the ops written.
fn record(
    store: &mut Store,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    pr: u64,
    marker: &Marker,
    merged_at_by_pr: &HashMap<u64, i64>,
) -> Result<(ChangeId, usize), UndoError> {
    let mut recorded = if matches!(marker.asked, Asked::Since { .. }) {
        order::record_legacy_times(store, repo, &marker.reverts, merged_at_by_pr)?
    } else {
        0
    };
    let got = ingest::pull(store, source, config, repo, pr)?;
    recorded += got.recorded;
    match store.record(Body::Undo {
        change: got.change,
        reverts: marker.reverts.clone(),
        asked: marker.asked.clone(),
        reason: Some(marker.reason.clone()),
    }) {
        Ok(_) => recorded += 1,
        Err(StoreError::Invalid(Invalid::Duplicate)) => {}
        Err(e) => return Err(e.into()),
    }
    Ok((got.change, recorded))
}

/// The undo's title, in the style of what it reverts: `area: sentence`
/// becomes `area: undo #N, sentence`, the house style its repo's subjects
/// keep.
fn title(x: &Change) -> String {
    let summary = x.intent.as_ref().map(|i| i.summary.as_str());
    match summary.map(|s| s.split_once(": ")) {
        Some(Some((area, sentence))) => format!("{area}: undo #{}, {sentence}", x.pr),
        Some(None) => format!("undo: #{}, {}", x.pr, summary.unwrap_or_default()),
        None => format!("undo: #{}", x.pr),
    }
}

fn body(
    reverts: &[&Change],
    left: &[&Change],
    gone: &[&Change],
    trunk: &str,
    conflicts: bool,
    marker: &Marker,
) -> String {
    let line = |x: &Change| {
        let after = x
            .landing
            .as_ref()
            .map(|l| l.after.to_string())
            .unwrap_or_default();
        format!(
            "#{}, which landed as {after} (Conary change `{}`)",
            x.pr, x.id
        )
    };
    let mut body = match reverts {
        [x] => format!("Undoes {}, by reverting that landing.", line(x)),
        _ => {
            let mut b = "Undoes these, newest first, by reverting each one's landing:\n".to_owned();
            for x in reverts {
                b += &format!("\n- {}", line(x));
            }
            b
        }
    };
    if !left.is_empty() {
        body += "\n\nLeft out, since each one's revert conflicts with the ones above: run the \
                 undo again for one of their own.\n";
        for x in left {
            body += &format!("\n- {}", line(x));
        }
    }
    if !gone.is_empty() {
        body += &format!("\n\nNot reverted, since {trunk} already lacks what each brought:\n");
        for x in gone {
            body += &format!("\n- {}", line(x));
        }
    }
    if conflicts {
        let prs: Vec<String> = reverts.iter().map(|x| format!("#{}", x.pr)).collect();
        let prs = prs.join(", ");
        body += &format!(
            "\n\nWhat came after {prs} on {trunk} builds on it, so this conflicts with {trunk}: \
             merge {trunk} in and resolve each conflict, keeping what came after and \
             taking out what {prs} brought."
        );
    }
    format!("{}\n\n{body}\n\n{}", marker.reason, marker.line())
}

pub(crate) mod order;

#[cfg(test)]
mod tests;
