//! The ledger's anchor kept off the box (burrow's `docs/CANON.md`): a
//! ref on GitHub naming the ledger's key and the newest op its writer
//! published. A hash chain can't show whole ops cut from its end, or a log
//! removed and started over, so the writer checks the log against this ref
//! before it writes anything, and checks it again as the ref stands when it
//! moves the ref on after, each under the ledger's lock. Between those it
//! holds the lock only while it writes, so a writer's reads of GitHub never
//! hold up another writer. What either check found the ref at is kept beside
//! the log before that lock is let go, so every writer's next check starts
//! there. Each move is a commit on the one before it, so the ref's history is
//! the anchor's.
//!
//! The ref is the ledger's identity: one ledger per repository, set up once
//! by [`init`]. A writer never makes a key, so losing the ledger's directory
//! can't quietly start another ledger; it's refused until the key is back.

use std::path::Path;

use ed25519_dalek::{SigningKey, VerifyingKey};

use conary_core::Store;
use conary_core::log::{self, Anchor, Checked, Lock, LogError};
use conary_core::store::{Prepared, StoreError};

use crate::api::{ApiCause, ApiError};

/// An anchor as GitHub keeps it: a commit on the ref, its message, and its
/// parents, the move before it (a move is never a merge).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub commit: String,
    pub message: String,
    pub parents: Vec<String>,
}

/// Where anchors are kept: refs in a repository.
pub trait Anchors {
    /// The commit `name` is at, if there's one.
    fn get(&self, repo: &str, name: &str) -> Result<Option<Kept>, ApiError>;
    /// One commit of a ref's history.
    fn commit(&self, repo: &str, sha: &str) -> Result<Kept, ApiError>;
    /// Moves `name` to a new commit on `parent` (making it when there's
    /// none) with `message`, only if it's still at `parent`.
    /// Returns the new commit.
    fn set(
        &self,
        repo: &str,
        name: &str,
        parent: Option<&str>,
        message: &str,
    ) -> Result<String, ApiError>;
}

#[derive(Debug)]
pub enum AnchorError {
    Api(ApiError),
    Store(StoreError),
    Log(LogError),
    /// The anchor on GitHub isn't one, is missing, or is another ledger's.
    Lost(String),
}

impl std::fmt::Display for AnchorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api(e) => e.fmt(f),
            Self::Store(e) => e.fmt(f),
            Self::Log(e) => e.fmt(f),
            Self::Lost(why) => write!(f, "the ledger's anchor: {why}"),
        }
    }
}

impl std::error::Error for AnchorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Api(e) => Some(e),
            _ => None,
        }
    }
}

impl From<ApiError> for AnchorError {
    fn from(e: ApiError) -> Self {
        Self::Api(e)
    }
}

impl From<StoreError> for AnchorError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<LogError> for AnchorError {
    fn from(e: LogError) -> Self {
        Self::Log(e)
    }
}

/// The ref that anchors the ledger, in its anchor repository.
pub const REF: &str = "refs/conary/anchor";

/// What the anchor on GitHub says: whose ledger it is, and the newest op its
/// writer published (none for a ledger set up with no ops yet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Remote {
    pub key: VerifyingKey,
    pub anchor: Option<Anchor>,
}

const KEY: &str = "key: ";
const ANCHOR: &str = "anchor: ";
const NO_OPS: &str = "none";

fn hex(key: &VerifyingKey) -> String {
    key.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

fn message(key: &VerifyingKey, anchor: Option<Anchor>) -> String {
    let (title, at) = match anchor {
        Some(a) => (
            format!("conary: the ledger's head is op {}", a.seq),
            a.to_string(),
        ),
        None => ("conary: a new ledger".to_owned(), NO_OPS.to_owned()),
    };
    format!("{title}\n\n{KEY}{}\n{ANCHOR}{at}\n", hex(key))
}

fn parse(kept: &Kept) -> Result<Remote, AnchorError> {
    let bad = || AnchorError::Lost(format!("commit {} isn't an anchor", kept.commit));
    let field = |prefix: &str| kept.message.lines().find_map(|l| l.strip_prefix(prefix));
    let key = field(KEY)
        .and_then(|k| {
            let mut bytes = [0u8; 32];
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = u8::from_str_radix(k.get(2 * i..2 * i + 2)?, 16).ok()?;
            }
            (k.len() == 64).then_some(bytes)
        })
        .and_then(|b| VerifyingKey::from_bytes(&b).ok())
        .ok_or_else(bad)?;
    let anchor = match field(ANCHOR).ok_or_else(bad)? {
        NO_OPS => None,
        a => Some(a.parse().map_err(|()| bad())?),
    };
    Ok(Remote { key, anchor })
}

fn fetch(anchors: &dyn Anchors, repo: &str) -> Result<Option<(Kept, Remote)>, AnchorError> {
    match anchors.get(repo, REF)? {
        Some(k) => {
            let remote = parse(&k)?;
            Ok(Some((k, remote)))
        }
        None => Ok(None),
    }
}

fn not_set_up(repo: &str) -> AnchorError {
    AnchorError::Lost(format!("{repo} has no {REF}: `cn init` sets the ledger up"))
}

fn same_ledger(repo: &str, remote: &Remote, key: &VerifyingKey) -> Result<(), AnchorError> {
    if &remote.key == key {
        return Ok(());
    }
    Err(AnchorError::Lost(format!(
        "{repo} anchors the ledger signed by {}, not this one ({})",
        hex(&remote.key),
        hex(key)
    )))
}

/// The checkpoints the log must hold besides `tip`'s: every move on the ref
/// since `checked`, the commit the copy beside the log says the writer last
/// checked it against (it keeps that only once the log was checked: `keep`),
/// or back to the move that set the ledger up when there's none. Every move
/// walked, `checked`'s included, must name this ledger's
/// key, have one parent, and come before the one after it, so a ref moved
/// back, by however many moves and whatever ops they name, or a longer
/// history in place of one the log acknowledged, is refused; checking each
/// against the log refuses a log rewritten past one of them. The walk stops
/// at that commit, never at an op it names, which a later move can name
/// again.
fn checkpoints(
    anchors: &dyn Anchors,
    repo: &str,
    tip: &Kept,
    remote: &Remote,
    checked: Option<&Checked>,
) -> Result<Vec<Anchor>, AnchorError> {
    let checked_at = checked.and_then(|c| c.at.as_deref());
    let mut checked_seq = checked
        .filter(|c| c.at.is_some())
        .map(|c| c.anchor.map_or(0, |a| a.seq));
    let mut checked_seq_verified = checked_seq == Some(0);
    let lost = |what: String| {
        let since = checked_at.map_or_else(|| "never".to_owned(), |c| format!("at commit {c}"));
        AnchorError::Lost(format!(
            "{repo}'s {REF} {what}, and the log was last checked {since}"
        ))
    };
    let mut held = Vec::new();
    let mut at = tip.clone();
    let mut newer = None;
    loop {
        let r = parse(&at)?;
        same_ledger(repo, &r, &remote.key)?;
        if at.parents.len() > 1 {
            return Err(lost(format!(
                "merges {} histories at commit {}",
                at.parents.len(),
                at.commit
            )));
        }
        let seq = r.anchor.map_or(0, |a| a.seq);
        if newer.is_some_and(|n| seq >= n) {
            return Err(lost(format!("went back at commit {}", at.commit)));
        }
        // The tip's is its caller's to check.
        if newer.is_some() {
            held.extend(r.anchor);
        }
        if checked_at == Some(at.commit.as_str()) {
            return Ok(held);
        }
        // `seq` strictly increases along the ref, so any commit at or below
        // `checked`'s commit sequence without matching `checked`'s commit can
        // never have `checked`'s commit as an ancestor. `keep` can pair a
        // newer `checked.anchor` with an older `checked.at` when upgrading a
        // commit-less anchor copy, so confirm `checked.at`'s own sequence
        // once before stopping.
        if let (Some(checked_at), Some(min)) = (checked_at, checked_seq)
            && seq <= min
        {
            let min = if checked_seq_verified {
                min
            } else {
                let checked_commit = match anchors.commit(repo, checked_at) {
                    Ok(commit) => commit,
                    Err(e) if matches!(e.cause(), Some(ApiCause::HttpStatus(404 | 422))) => {
                        return Err(lost("never passed that commit".into()));
                    }
                    Err(e) => return Err(e.into()),
                };
                let checked_remote = parse(&checked_commit)?;
                same_ledger(repo, &checked_remote, &remote.key)?;
                let actual = checked_remote.anchor.map_or(0, |a| a.seq);
                checked_seq = Some(actual);
                checked_seq_verified = true;
                actual
            };
            if seq <= min {
                return Err(lost(format!("went back at commit {}", at.commit)));
            }
        }
        newer = Some(seq);
        let Some(parent) = at.parents.first().cloned() else {
            return match (checked_at, r.anchor) {
                (None, None) => Ok(held),
                (None, Some(_)) => Err(lost(format!(
                    "starts at commit {}, not a new ledger",
                    at.commit
                ))),
                (Some(_), _) => Err(lost("never passed that commit".into())),
            };
        };
        at = anchors.commit(repo, &parent)?;
    }
}

/// Refuses `ops`, a whole log, unless it holds every one of the ref's
/// `checkpoints`.
/// Keeps `tip` as the move the ref was last checked at, once the log is found
/// to hold it and before `lock`, which the ref was read under, is let go: a
/// ref put back behind it is then refused to every writer. A copy that already
/// names it is left alone, since readers watch the file. One with no commit
/// can name a newer op than a ref put back, so the newer op stays.
fn keep(lock: &Lock, checked: &Checked, tip: &Kept, remote: &Remote) -> Result<(), LogError> {
    if checked.at.as_deref() == Some(tip.commit.as_str()) {
        return Ok(());
    }
    let newest = [checked.anchor, remote.anchor]
        .into_iter()
        .flatten()
        .max_by_key(|a| a.seq);
    log::save_anchor(lock, newest, &tip.commit)
}

/// Sets up the ledger at `dir`, its key at `key_path`, anchored in `repo`,
/// and returns its anchor. Run again, it finishes a set-up that stopped
/// partway and changes nothing on one that's done. With an anchor already in
/// `repo`, it only takes the key that anchor names: a ledger whose key was
/// lost needs it back, never a new one. With none there, a log that already
/// has ops is refused, since it lost its anchor.
pub fn init(
    dir: &Path,
    key_path: &Path,
    anchors: &dyn Anchors,
    repo: &str,
) -> Result<Remote, AnchorError> {
    let lock = Lock::take(dir)?;
    let (remote, at) = match fetch(anchors, repo)? {
        Some((tip, remote)) => {
            let key = log::load_signing_key(key_path).map_err(|e| match e {
                LogError::NoKey(path) => AnchorError::Lost(format!(
                    "{repo} anchors the ledger signed by {}; put its key back at {}",
                    hex(&remote.key),
                    path.display()
                )),
                e => e.into(),
            })?;
            same_ledger(repo, &remote, &key.verifying_key())?;
            // Setting up again is how a ledger is recovered, so it takes
            // nothing from the box but the log and checks every move.
            let held = checkpoints(anchors, repo, &tip, &remote, None)?;
            let all: Vec<Anchor> = held.into_iter().chain(remote.anchor).collect();
            log::verify(dir, &remote.key, &all, true)?;
            (remote, tip.commit)
        }
        None => {
            let key = log::load_or_create_key(key_path)?.verifying_key();
            if log::verify(dir, &key, &[], true)?.head.is_some() {
                return Err(AnchorError::Lost(format!(
                    "{repo} has no {REF}, but the log has ops"
                )));
            }
            let at = anchors.set(repo, REF, None, &message(&key, None))?;
            (Remote { key, anchor: None }, at)
        }
    };
    log::save_anchor(&lock, remote.anchor, &at)?;
    Ok(remote)
}

/// The ledger, open for writing, once the anchor on GitHub is found to be
/// its own, every move on it since the copy beside the log goes forward, and
/// the log holds each of them. The anchor is read under the ledger's lock and
/// the log isn't touched until it's checked against it. A ref found past the
/// copy is kept there. Then the lock is let go: the store takes it for each
/// write, [`Anchored::hold`] for a batch of them, which checks the ref again
/// first, and [`Anchored::publish`] for the move.
pub struct Anchored {
    pub store: Store,
    repo: String,
    key: VerifyingKey,
}

pub fn open(
    dir: &Path,
    key: SigningKey,
    anchors: &dyn Anchors,
    repo: &str,
) -> Result<Anchored, AnchorError> {
    // Verify and replay the log's current prefix before taking the writer
    // lock, so opening under the lock reads only what other writers appended
    // since. A prepare failure is left to the locked open after the anchor is
    // checked, keeping error order and handling a concurrent write cleanly.
    open_from(
        &mut Store::prepare(dir, key.clone()).ok(),
        dir,
        key,
        anchors,
        repo,
    )
}

/// [`open`], from the log already verified and replayed as far as
/// `prepared` goes, such as a daemon's [`conary_core::Kept`]: under the lock
/// it's reused only when the log is the same file and its first bytes still
/// hash as verified, and read on from there; anything else reads the log
/// whole. With none, the log is read whole under the lock. It's taken only
/// once the anchor on GitHub is checked, so an open that fails before, on
/// GitHub, leaves it for its caller to keep.
pub fn open_from(
    prepared: &mut Option<Prepared>,
    dir: &Path,
    key: SigningKey,
    anchors: &dyn Anchors,
    repo: &str,
) -> Result<Anchored, AnchorError> {
    let lock = Lock::take(dir)?;
    let (kept, remote) = fetch(anchors, repo)?.ok_or_else(|| not_set_up(repo))?;
    same_ledger(repo, &remote, &key.verifying_key())?;
    let checked = log::load_checked(dir)?;
    let held = checkpoints(anchors, repo, &kept, &remote, Some(&checked))?;
    let opening = Store::open_prepared(prepared.take(), lock, key)?;
    opening.check_all(&held)?;
    if let Some(a) = remote.anchor {
        opening.check(a).map_err(StoreError::Log)?;
    }
    keep(opening.lock(), &checked, &kept, &remote)?;
    let store = opening.finish()?;
    Ok(Anchored {
        store,
        repo: repo.to_owned(),
        key: remote.key,
    })
}

impl Anchored {
    /// Takes the ledger's lock again, for a writer that let it go after
    /// [`open`] or its last hold, and holds it until [`Anchored::release`]:
    /// it catches up on what other writers appended since, then reads the
    /// ref as it stands and checks it as [`Anchored::publish`] does, before
    /// anything is written under it. A check that fails lets the lock go.
    pub fn hold(&mut self, anchors: &dyn Anchors) -> Result<(), AnchorError> {
        let Self { store, repo, key } = self;
        store.hold()?;
        let checked = store
            .writer()
            .map_err(AnchorError::from)
            .and_then(|writer| check(&writer, anchors, repo, key).map(drop));
        if checked.is_err() {
            store.release();
        }
        checked
    }

    /// Lets go the lock [`Anchored::hold`] took.
    pub fn release(&mut self) {
        self.store.release();
    }

    /// Moves the anchor on GitHub to the log's head, and keeps a copy beside
    /// the log for readers, all under the ledger's lock. Other writers may
    /// have written and moved the ref since this one checked it, so the ref
    /// is read again as it stands: its tip and every move since the newest
    /// check any writer kept beside the log must name this ledger, go
    /// forward and be held by the log. That tip is kept as checked, and the
    /// move is made on it, only if it's still there. Nothing to move when the
    /// ref already names the log's head.
    pub fn publish(&mut self, anchors: &dyn Anchors) -> Result<(), AnchorError> {
        let Self { store, repo, key } = self;
        let writer = store.writer()?;
        let (tip, remote) = check(&writer, anchors, repo, key)?;
        let head = writer.head();
        let at = if head == remote.anchor {
            tip.commit
        } else {
            let message = message(key, head);
            anchors.set(repo, REF, Some(&tip.commit), &message)?
        };
        log::save_anchor(writer.lock(), head, &at)?;
        Ok(())
    }
}

/// Reads the ref as it stands, under `writer`'s lock, and refuses it unless
/// its tip and every move since the newest check any writer kept beside the
/// log name this ledger, go forward and are held by the log. Then keeps the
/// tip as checked, and returns it.
fn check(
    writer: &conary_core::store::Writer<'_>,
    anchors: &dyn Anchors,
    repo: &str,
    key: &VerifyingKey,
) -> Result<(Kept, Remote), AnchorError> {
    let checked = log::load_checked(writer.lock().dir())?;
    let (tip, remote) = fetch(anchors, repo)?.ok_or_else(|| not_set_up(repo))?;
    same_ledger(repo, &remote, key)?;
    let held: Vec<Anchor> = checkpoints(anchors, repo, &tip, &remote, Some(&checked))?
        .into_iter()
        .chain(remote.anchor)
        .collect();
    writer.check_all(&held)?;
    // Before the move, which can fail.
    keep(writer.lock(), &checked, &tip, &remote)?;
    Ok((tip, remote))
}

/// Checks the log at `dir` against the anchor on GitHub: the remote check,
/// on demand, for anyone who can read the log. It takes nothing from the
/// box but the log: every move since the ledger was set up is checked, so a
/// copy beside the log rewritten with the log can't shorten it, and every
/// op, sealed or not, is read and verified ([`log::verify`], in full). The
/// anchor is read before the log, so a writer at work can only have added
/// to the log since.
pub fn verify(
    dir: &Path,
    key: &VerifyingKey,
    anchors: &dyn Anchors,
    repo: &str,
) -> Result<Option<Anchor>, AnchorError> {
    verify_log(dir, key, anchors, repo, true).map(|(anchor, _)| anchor)
}

/// [`verify`], or, not `full`, the quick check: the ref's tip only, and of
/// the log the newest checkpoint and the active log after it, each op's
/// signature checked, with any sealed op the tip names read from its
/// segment. Returns the tip's anchor and what was read.
pub fn verify_log(
    dir: &Path,
    key: &VerifyingKey,
    anchors: &dyn Anchors,
    repo: &str,
    full: bool,
) -> Result<(Option<Anchor>, log::Verified), AnchorError> {
    let (tip, remote) = fetch(anchors, repo)?.ok_or_else(|| not_set_up(repo))?;
    same_ledger(repo, &remote, key)?;
    let held = if full {
        checkpoints(anchors, repo, &tip, &remote, None)?
    } else {
        Vec::new()
    };
    let all: Vec<Anchor> = held.into_iter().chain(remote.anchor).collect();
    let verified = log::verify(dir, key, &all, full)?;
    Ok((remote.anchor, verified))
}

#[cfg(test)]
mod tests;
