//! Reading the ledger: once, as `cn` does, or kept in memory and read again
//! only when the log has changed, as conaryd does. Read again, it's read
//! forward: what was appended since is read and verified, once what was read
//! before is proved still the log's ([`log::Follow`]); anything else reads it
//! whole again.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ed25519_dalek::VerifyingKey;

use crate::id::OpId;
use crate::ledger::{Invalid, Ledger};
use crate::log::{self, LogError};

#[derive(Debug)]
pub enum ReadError {
    Log(LogError),
    /// The log verifies, but an op in it doesn't apply.
    Invalid(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Log(e) => e.fmt(f),
            Self::Invalid(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for ReadError {}

impl From<LogError> for ReadError {
    fn from(e: LogError) -> Self {
        Self::Log(e)
    }
}

/// The log's, the anchor copy's and the manifest's file, size and change
/// time: when none moved, neither did the ledger. The change time is the
/// kernel's, moved by every write and every change of times, and no writer
/// sets it back, so an edit that keeps the size and puts the modification
/// time back still moves it. The anchor copy and the manifest are renamed
/// into place, so a new one is a new file as well.
type Stamp = [Option<(u64, u64, i64, i64)>; 3];

pub struct Reader {
    dir: PathBuf,
    key: VerifyingKey,
    ledger: Arc<Ledger>,
    stamp: Stamp,
    /// What it verified, to read forward from.
    follow: log::Follow,
}

fn stamp(dir: &Path) -> Stamp {
    [
        log::log_path(dir),
        log::anchor_path(dir),
        log::manifest_path(dir),
    ]
    .map(|path| {
        fs::metadata(path)
            .ok()
            .map(|m| (m.ino(), m.len(), m.ctime(), m.ctime_nsec()))
    })
}

/// The ledger at `dir`, verified against `key` and the anchor beside it.
pub fn read(dir: &Path, key: &VerifyingKey) -> Result<Ledger, ReadError> {
    whole(dir, key).map(|(_, ledger)| ledger)
}

/// The same, as it stood at `at`, in milliseconds since the Unix epoch
/// (`at` in burrow's docs/CANON.md): replayed from the newest checkpoint no
/// op up to which was recorded past `at`, and only what the log held then
/// after it. What it reads is verified as ever: that checkpoint, the
/// segments it replays, each held to the hash its own checkpoint signed,
/// the active log whole, and the anchor beside the log.
pub fn read_at(dir: &Path, key: &VerifyingKey, at: i64) -> Result<Ledger, ReadError> {
    // The anchor before the log, as `whole` loads it.
    let anchor = log::load_anchor(dir)?;
    log::active::settled(dir, || read_at_once(dir, key, anchor, at))
}

/// Why a replay at a time stopped reading the sealed segments.
enum Stop {
    /// It reached an op recorded past the time: nothing after it was
    /// present then, even if a clock stepped back.
    Past,
    Failed(ReadError),
}

impl From<LogError> for Stop {
    fn from(e: LogError) -> Self {
        Self::Failed(e.into())
    }
}

struct AtState {
    ledger: Ledger,
    invalid: Option<(OpId, Invalid)>,
    past: bool,
    saw: Option<OpId>,
}

impl AtState {
    fn apply(&mut self, op: &crate::op::Op, at: i64) -> bool {
        if op.op.at > at {
            return false;
        }
        if self.invalid.is_none() {
            match self.ledger.check(&op.op.body) {
                Ok(()) => self.ledger.apply(op),
                Err(e) => self.invalid = Some((op.id, e)),
            }
        }
        true
    }
}

fn read_at_once(
    dir: &Path,
    key: &VerifyingKey,
    anchor: Option<log::Anchor>,
    at: i64,
) -> Result<Ledger, ReadError> {
    let mark = log::Mark::load(dir);
    let mut active = log::active::Active::open(dir, key)?;
    let manifest = active.manifest.take();
    let base = active.start.base;
    let origin = log::Origin::at(dir, key, manifest.as_ref(), at);
    let make_state = || -> Result<AtState, ReadError> {
        let mut state = AtState {
            ledger: origin.ledger()?,
            invalid: None,
            past: false,
            saw: None,
        };
        let sealed =
            log::active::sealed_after(dir, key, manifest.as_ref(), origin.head(), |_, op| {
                if state.apply(&op, at) {
                    Ok(())
                } else {
                    Err(Stop::Past)
                }
            });
        match sealed {
            Ok(()) => {}
            Err(Stop::Past) => state.past = true,
            Err(Stop::Failed(e)) => return Err(e),
        }
        Ok(state)
    };
    let (_, _, state) = active.stream(key, mark.as_ref(), true, make_state, |state, seq, op| {
        if anchor.is_some_and(|a| a.seq == seq) {
            state.saw = Some(op.id);
        }
        if !state.past && !state.apply(&op, at) {
            state.past = true;
        }
        Ok::<(), ReadError>(())
    })?;
    if let Some(a) = anchor {
        if base.is_some_and(|b| a.seq <= b.seq) {
            log::active::check_anchors(dir, key, base, &[], &[a])?;
        } else {
            a.found(state.saw)?;
        }
    }
    if let Some((id, e)) = state.invalid {
        return Err(ReadError::Invalid(format!(
            "op {id} in the log doesn't apply: {e}"
        )));
    }
    Ok(state.ledger)
}

/// The ledger at `dir` read whole, as [`read`] reads it, and what was read
/// of the log, to follow it forward from.
pub(crate) fn whole(dir: &Path, key: &VerifyingKey) -> Result<(log::Follow, Ledger), ReadError> {
    // Load the anchor before the log: a writer appends before it replaces the
    // anchor, so an anchor loaded first is already in any log read after.
    let anchor = log::load_anchor(dir)?;
    let (follow, (ledger, invalid)) = log::Follow::start_with(
        dir,
        key,
        |origin| Ok::<_, ReadError>((origin.ledger()?, None::<(OpId, Invalid)>)),
        |(ledger, invalid), op| {
            if invalid.is_none() {
                match ledger.check(&op.op.body) {
                    Ok(()) => ledger.apply(&op),
                    Err(e) => *invalid = Some((op.id, e)),
                }
            }
            Ok(())
        },
    )?;
    #[cfg(test)]
    tests::after_log_read();
    if let Some(anchor) = anchor {
        follow.holds_at(dir, key, anchor)?;
    }
    if let Some((id, e)) = invalid {
        return Err(ReadError::Invalid(format!(
            "op {id} in the log doesn't apply: {e}"
        )));
    }
    Ok((follow, ledger))
}

impl Reader {
    /// The ledger at `dir`, verified against `key` and the anchor beside it.
    pub fn open(dir: &Path, key: VerifyingKey) -> Result<Self, ReadError> {
        let stamp = stamp(dir);
        let (follow, ledger) = whole(dir, &key)?;
        Ok(Self {
            dir: dir.to_owned(),
            key,
            ledger: Arc::new(ledger),
            stamp,
            follow,
        })
    }

    /// Where it reads the ledger from, and the key it checks it with: for
    /// a read of its own, such as one at a time ([`read_at`]), that needn't
    /// hold up whoever shares this reader.
    pub fn source(&self) -> (PathBuf, VerifyingKey) {
        (self.dir.clone(), self.key)
    }

    /// The ledger as it was last read, without reading the log again. After
    /// a refresh that failed on an op that verified but doesn't apply, it
    /// holds the ops before that one: every later refresh fails as a whole
    /// read of that log does.
    pub fn ledger(&self) -> Arc<Ledger> {
        Arc::clone(&self.ledger)
    }

    /// The ledger as the log now holds it, read again only if the log or
    /// the anchor beside it changed since the last read. It's read forward
    /// ([`log::Follow`]): only what was appended, every line of it verified,
    /// and the anchor beside the log checked against it, once what was read
    /// before is proved still the log's. A log replaced, cut short or edited,
    /// or any check of a forward read that fails, reads it whole again, and
    /// that read decides. A read that fails keeps nothing of it: the next one
    /// tries again. What it returns is a snapshot, so a call can go on
    /// reading it while the next refresh reads the log again; one still held
    /// is never changed under it.
    pub fn refresh(&mut self) -> Result<Arc<Ledger>, ReadError> {
        let now = stamp(&self.dir);
        if now != self.stamp {
            if !matches!(self.forward(), Ok(true)) {
                let (follow, ledger) = whole(&self.dir, &self.key)?;
                self.follow = follow;
                self.ledger = Arc::new(ledger);
            }
            self.stamp = now;
        }
        Ok(Arc::clone(&self.ledger))
    }

    /// Reads forward ([`forward`]), a snapshot a call still holds copied,
    /// never changed.
    fn forward(&mut self) -> Result<bool, ReadError> {
        let Self {
            dir,
            key,
            ledger,
            follow,
            ..
        } = self;
        forward(dir, key, follow, || Arc::make_mut(ledger))
    }
}

/// Reads the log at `dir` forward from `follow`, applying what was appended
/// to the ledger `ledger` gives, which it asks for only when there's any:
/// `false` when what `follow` holds may not be the log's, so it starts again
/// from the beginning. An error is a check of the forward read that failed,
/// which a whole read then decides; one on an op that doesn't apply leaves
/// the ledger with the ops before it, and `follow` never read forward again.
pub(crate) fn forward<'a>(
    dir: &Path,
    key: &VerifyingKey,
    follow: &mut log::Follow,
    ledger: impl FnOnce() -> &'a mut Ledger,
) -> Result<bool, ReadError> {
    // Load the anchor before the log, as `whole` does: a concurrent append
    // and anchor update must not look unanchored and force a whole read.
    let anchor = log::load_anchor(dir)?;
    let log::Next::Read(step) = follow.next(dir, key)? else {
        return Ok(false);
    };
    #[cfg(test)]
    tests::after_log_read();
    if let Some(anchor) = anchor {
        follow.holds(dir, key, &step, anchor)?;
    }
    if !step.ops.is_empty() {
        let ledger = ledger();
        for op in &step.ops {
            if let Err(e) = ledger.check(&op.op.body) {
                follow.forget();
                return Err(ReadError::Invalid(format!(
                    "op {} in the log doesn't apply: {e}",
                    op.id
                )));
            }
            ledger.apply(op);
        }
    }
    follow.take(&step);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use crate::id::ChangeId;
    use crate::op::{Actor, ActorKind, Body};

    fn observe(store: &mut Store, pr: u64) {
        store
            .record(Body::Observe {
                change: ChangeId::new().unwrap(),
                repo: "o/r".parse().unwrap(),
                pr,
                author: Actor {
                    kind: ActorKind::Person,
                    login: "someone".into(),
                    id: None,
                    session: None,
                },
            })
            .unwrap();
    }

    fn observe_at(store: &mut Store, pr: u64, at: i64) {
        store
            .record_at(
                Body::Observe {
                    change: ChangeId::new().unwrap(),
                    repo: "o/r".parse().unwrap(),
                    pr,
                    author: Actor {
                        kind: ActorKind::Person,
                        login: "someone".into(),
                        id: None,
                        session: None,
                    },
                },
                at,
            )
            .unwrap();
    }

    #[test]
    fn a_read_at_a_time_holds_what_the_log_held_then() {
        let dir = tempfile::tempdir().unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
        let public = key.verifying_key();
        let lock = log::Lock::take(dir.path()).unwrap();
        log::save_anchor(&lock, None, "c0").unwrap();
        let mut store = Store::open(lock, key, None).unwrap();
        // The third is recorded at a time before the second's: a clock
        // stepped back.
        for (pr, at) in [(1, 100), (2, 300), (3, 200)] {
            observe_at(&mut store, pr, at);
        }
        let prs = |at| -> Vec<u64> {
            read_at(dir.path(), &public, at)
                .unwrap()
                .changes()
                .map(|c| c.pr)
                .collect()
        };
        assert_eq!(prs(99), Vec::<u64>::new());
        assert_eq!(prs(100), [1]);
        assert_eq!(prs(299), [1]);
        // At 250 the log held only the first: the third was appended after
        // the second, whatever its time says.
        assert_eq!(prs(250), [1]);
        assert_eq!(prs(300), [1, 2, 3]);
        assert_eq!(prs(i64::MAX), [1, 2, 3]);
        // The log is verified whole all the same: an op recorded after
        // `at` that was edited fails it.
        let log = log::log_path(dir.path());
        let text = fs::read_to_string(&log).unwrap();
        let (kept, last) = text.trim_end().rsplit_once('\n').unwrap();
        fs::write(
            &log,
            format!("{kept}\n{}\n", last.replace("someone", "somebody")),
        )
        .unwrap();
        assert!(read_at(dir.path(), &public, 100).is_err());
    }

    #[test]
    fn a_refresh_reads_what_was_written_since_and_keeps_the_old_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
        let public = key.verifying_key();
        let lock = log::Lock::take(dir.path()).unwrap();
        log::save_anchor(&lock, None, "c0").unwrap();
        let mut store = Store::open(lock, key, None).unwrap();
        observe(&mut store, 1);
        let mut reader = Reader::open(dir.path(), public).unwrap();
        let before = reader.refresh().unwrap();
        assert_eq!(before.changes().count(), 1);
        observe(&mut store, 2);
        let after = reader.refresh().unwrap();
        assert_eq!(after.changes().count(), 2);
        // A call still reading the old snapshot isn't changed under it.
        assert_eq!(before.changes().count(), 1);
        // Nothing written, nothing read: the same snapshot.
        assert!(Arc::ptr_eq(&after, &reader.refresh().unwrap()));
    }

    #[test]
    fn a_new_anchor_copy_is_read_even_when_its_size_and_time_are_the_old_ones() {
        let dir = tempfile::tempdir().unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
        let public = key.verifying_key();
        let lock = log::Lock::take(dir.path()).unwrap();
        log::save_anchor(&lock, None, "c0").unwrap();
        let mut store = Store::open(lock, key, None).unwrap();
        observe(&mut store, 1);
        let head = store.head().unwrap();
        log::save_anchor(store.writer().unwrap().lock(), Some(head), "c1").unwrap();
        let mut reader = Reader::open(dir.path(), public).unwrap();
        // An anchor naming an op the log doesn't hold, in a copy the same
        // size and with the same time as the one it replaces.
        let path = log::anchor_path(dir.path());
        let was = fs::metadata(&path).unwrap().modified().unwrap();
        let text = head.to_string();
        let last = if text.ends_with('0') { "1" } else { "0" };
        let other: log::Anchor = format!("{}{last}", &text[..text.len() - 1])
            .parse()
            .unwrap();
        log::save_anchor(store.writer().unwrap().lock(), Some(other), "c1").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(was)
            .unwrap();
        let got = reader.refresh();
        assert!(
            matches!(got, Err(ReadError::Log(LogError::Unanchored(_)))),
            "{got:?}"
        );
    }

    #[test]
    fn an_edit_in_place_that_keeps_the_size_and_the_time_is_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
        let public = key.verifying_key();
        let lock = log::Lock::take(dir.path()).unwrap();
        log::save_anchor(&lock, None, "c0").unwrap();
        let mut store = Store::open(lock, key, None).unwrap();
        observe(&mut store, 1);
        let mut reader = Reader::open(dir.path(), public).unwrap();
        let log = log::log_path(dir.path());
        let was = fs::metadata(&log).unwrap().modified().unwrap();
        let text = fs::read_to_string(&log).unwrap();
        let mut file = fs::File::options().write(true).open(&log).unwrap();
        std::io::Write::write_all(&mut file, text.replace("someone", "somebdy").as_bytes())
            .unwrap();
        file.set_modified(was).unwrap();
        drop(file);
        assert_eq!(fs::metadata(&log).unwrap().modified().unwrap(), was);
        assert!(reader.refresh().is_err());
    }

    #[test]
    fn a_log_that_stops_verifying_fails_the_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
        let public = key.verifying_key();
        let lock = log::Lock::take(dir.path()).unwrap();
        log::save_anchor(&lock, None, "c0").unwrap();
        let mut store = Store::open(lock, key, None).unwrap();
        observe(&mut store, 1);
        let mut reader = Reader::open(dir.path(), public).unwrap();
        let log = log::log_path(dir.path());
        let text = fs::read_to_string(&log).unwrap();
        fs::write(&log, text.replace("someone", "somebody")).unwrap();
        assert!(reader.refresh().is_err());
    }

    /// A ledger in a directory of its own, `n` ops in it, its writer and
    /// its key's public half.
    fn ledger_of(n: u64) -> (tempfile::TempDir, Store, VerifyingKey) {
        let dir = tempfile::tempdir().unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
        let public = key.verifying_key();
        let lock = log::Lock::take(dir.path()).unwrap();
        log::save_anchor(&lock, None, "c0").unwrap();
        let mut store = Store::open(lock, key, None).unwrap();
        for pr in 0..n {
            observe(&mut store, pr);
        }
        (dir, store, public)
    }

    /// A refresh after a small append reads that append and nothing it
    /// read before; with nothing appended, nothing.
    #[test]
    fn a_refresh_reads_forward_only_what_was_appended() {
        let (dir, mut store, public) = ledger_of(20);
        let before = log::lines_read();
        let mut reader = Reader::open(dir.path(), public).unwrap();
        assert_eq!(log::lines_read() - before, 20);
        observe(&mut store, 100);
        let before = log::lines_read();
        assert_eq!(reader.refresh().unwrap().changes().count(), 21);
        assert_eq!(log::lines_read() - before, 1, "read more than the append");
        // Its anchor copy moved, and nothing else: no op read.
        let head = store.head().unwrap();
        log::save_anchor(store.writer().unwrap().lock(), Some(head), "c1").unwrap();
        let before = log::lines_read();
        reader.refresh().unwrap();
        assert_eq!(log::lines_read() - before, 0);
        // The ledger a whole read gives: the same head and changes.
        let (forward, whole) = (
            reader.refresh().unwrap(),
            read(dir.path(), &public).unwrap(),
        );
        assert_eq!(forward.head(), whole.head());
        let ids = |l: &Ledger| l.changes().map(|c| (c.id, c.pr)).collect::<Vec<_>>();
        assert_eq!(ids(&forward), ids(&whole));
    }

    /// A log replaced, even by the very same bytes, is read whole again.
    #[test]
    fn a_replaced_log_is_read_whole_again() {
        let (dir, mut store, public) = ledger_of(5);
        let mut reader = Reader::open(dir.path(), public).unwrap();
        observe(&mut store, 9);
        let path = log::log_path(dir.path());
        let copy = dir.path().join("copy");
        fs::copy(&path, &copy).unwrap();
        fs::rename(&copy, &path).unwrap();
        let before = log::lines_read();
        assert_eq!(reader.refresh().unwrap().changes().count(), 6);
        assert_eq!(log::lines_read() - before, 6, "not read whole");
    }

    /// A line still being written is left for the next refresh: no error,
    /// and nothing of it read or mended.
    #[test]
    fn a_line_still_being_written_is_left_for_the_next_refresh() {
        let (dir, mut store, public) = ledger_of(3);
        observe(&mut store, 9);
        let path = log::log_path(dir.path());
        let text = fs::read_to_string(&path).unwrap();
        let (kept, last) = text.trim_end().rsplit_once('\n').unwrap();
        fs::write(&path, format!("{kept}\n")).unwrap();
        let mut reader = Reader::open(dir.path(), public).unwrap();
        let mut file = fs::File::options().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut file, &last.as_bytes()[..last.len() / 2]).unwrap();
        let size = fs::metadata(&path).unwrap().len();
        assert_eq!(reader.refresh().unwrap().changes().count(), 3);
        assert_eq!(fs::metadata(&path).unwrap().len(), size, "mended");
        std::io::Write::write_all(&mut file, &last.as_bytes()[last.len() / 2..]).unwrap();
        std::io::Write::write_all(&mut file, b"\n").unwrap();
        assert_eq!(reader.refresh().unwrap().changes().count(), 4);
    }

    /// An op appended whose signature doesn't verify fails a refresh as it
    /// fails a whole read, and keeps failing it.
    #[test]
    fn a_bad_signature_appended_fails_the_refresh_as_a_whole_read() {
        let (dir, mut store, public) = ledger_of(3);
        let mut reader = Reader::open(dir.path(), public).unwrap();
        observe(&mut store, 9);
        let path = log::log_path(dir.path());
        let text = fs::read_to_string(&path).unwrap();
        let (kept, last) = text.trim_end().rsplit_once('\n').unwrap();
        let at = last.find("\"sig\":\"").unwrap() + 7;
        let digit = if &last[at..=at] == "0" { "1" } else { "0" };
        fs::write(
            &path,
            format!("{kept}\n{}{digit}{}\n", &last[..at], &last[at + 1..]),
        )
        .unwrap();
        let whole = read(dir.path(), &public)
            .map(drop)
            .map_err(|e| e.to_string());
        let refreshed = reader.refresh().map(drop).map_err(|e| e.to_string());
        assert!(whole.is_err());
        assert_eq!(refreshed, whole);
        assert_eq!(reader.refresh().map(drop).map_err(|e| e.to_string()), whole);
    }

    /// Trailing bytes without a newline that are not a valid torn JSON write
    /// fail a refresh just as a whole read fails, and do not cache the new
    /// stamp so later refreshes keep failing instead of serving a stale ledger.
    #[test]
    fn a_corrupt_unterminated_tail_fails_the_refresh_and_is_not_cached() {
        // Malformed non-JSON bytes and invalid UTF-8 without a newline.
        for junk in [b"not json".as_slice(), b"\xff\xfe".as_slice()] {
            let (dir, _store, public) = ledger_of(3);
            let mut reader = Reader::open(dir.path(), public).unwrap();
            let path = log::log_path(dir.path());
            let mut file = fs::File::options().append(true).open(&path).unwrap();
            std::io::Write::write_all(&mut file, junk).unwrap();
            drop(file);
            let whole = read(dir.path(), &public)
                .map(drop)
                .map_err(|e| e.to_string());
            assert!(whole.is_err());
            assert_eq!(
                reader.refresh().map(drop).map_err(|e| e.to_string()),
                whole,
                "first refresh disagreed on {junk:?}"
            );
            assert_eq!(
                reader.refresh().map(drop).map_err(|e| e.to_string()),
                whole,
                "second refresh served cached snapshot on {junk:?}"
            );
        }

        // Complete op with a bad signature and no trailing newline, preceded by
        // a valid appended line so both `whole` and `rest` are non-empty.
        let (dir, mut store, public) = ledger_of(3);
        let mut reader = Reader::open(dir.path(), public).unwrap();
        observe(&mut store, 9);
        observe(&mut store, 10);
        let path = log::log_path(dir.path());
        let text = fs::read_to_string(&path).unwrap();
        let (kept, last) = text.trim_end().rsplit_once('\n').unwrap();
        let at = last.find("\"sig\":\"").unwrap() + 7;
        let digit = if &last[at..=at] == "0" { "1" } else { "0" };
        fs::write(
            &path,
            format!("{kept}\n{}{digit}{}", &last[..at], &last[at + 1..]),
        )
        .unwrap();
        let whole = read(dir.path(), &public)
            .map(drop)
            .map_err(|e| e.to_string());
        assert!(whole.is_err());
        assert_eq!(reader.refresh().map(drop).map_err(|e| e.to_string()), whole);
        assert_eq!(reader.refresh().map(drop).map_err(|e| e.to_string()), whole);
        assert_eq!(reader.ledger().changes().count(), 3);
    }

    /// A complete valid op appended without a trailing newline is included by
    /// `refresh` just as by a whole read, and terminating it later does not
    /// duplicate it.
    #[test]
    fn a_complete_unterminated_op_appended_is_read_by_refresh() {
        let (dir, mut store, public) = ledger_of(3);
        observe(&mut store, 9);
        let path = log::log_path(dir.path());
        let text = fs::read_to_string(&path).unwrap();
        let (kept, last) = text.trim_end().rsplit_once('\n').unwrap();
        fs::write(&path, format!("{kept}\n")).unwrap();
        let mut reader = Reader::open(dir.path(), public).unwrap();
        let mut file = fs::File::options().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut file, last.as_bytes()).unwrap();
        assert_eq!(reader.refresh().unwrap().changes().count(), 4);
        assert_eq!(
            reader.refresh().unwrap().head(),
            read(dir.path(), &public).unwrap().head()
        );
        std::io::Write::write_all(&mut file, b"\n").unwrap();
        assert_eq!(reader.refresh().unwrap().changes().count(), 4);
    }

    thread_local! {
        static AFTER_LOG_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn after_log_read() {
        let hook = AFTER_LOG_READ.with(|cell| cell.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    struct HookGuard;

    impl Drop for HookGuard {
        fn drop(&mut self) {
            AFTER_LOG_READ.with(|cell| {
                cell.borrow_mut().take();
            });
        }
    }

    fn on_after_log_read(f: impl FnOnce() + 'static) -> HookGuard {
        AFTER_LOG_READ.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(f));
        });
        HookGuard
    }

    /// A writer appending an op and advancing the anchor while a whole read
    /// (`read` or `Reader::open`) is reading the log must not make the anchor
    /// check fail with `Unanchored`.
    #[test]
    fn a_concurrent_append_and_anchor_update_does_not_break_a_whole_read() {
        let (dir, mut store, public) = ledger_of(3);
        let head = store.head().unwrap();
        log::save_anchor(store.writer().unwrap().lock(), Some(head), "c1").unwrap();
        let store = std::rc::Rc::new(std::cell::RefCell::new(store));

        // `read` sees the pre-append log while the anchor advances to op 4.
        let s = std::rc::Rc::clone(&store);
        let _guard = on_after_log_read(move || {
            let mut s = s.borrow_mut();
            observe(&mut s, 100);
            let head = s.head().unwrap();
            log::save_anchor(s.writer().unwrap().lock(), Some(head), "c2").unwrap();
        });
        let ledger = read(dir.path(), &public).unwrap();
        assert_eq!(ledger.changes().count(), 3);

        // `Reader::open` under the same interleaving succeeds and the next
        // `refresh` picks up the op written concurrently.
        let s = std::rc::Rc::clone(&store);
        let _guard = on_after_log_read(move || {
            let mut s = s.borrow_mut();
            observe(&mut s, 101);
            let head = s.head().unwrap();
            log::save_anchor(s.writer().unwrap().lock(), Some(head), "c3").unwrap();
        });
        let mut reader = Reader::open(dir.path(), public).unwrap();
        assert_eq!(reader.ledger().changes().count(), 4);
        assert_eq!(reader.refresh().unwrap().changes().count(), 5);
    }

    /// A writer appending an op and advancing the anchor while `refresh` is
    /// reading forward must not look unanchored and force a whole read.
    #[test]
    fn a_concurrent_append_and_anchor_update_does_not_break_a_forward_refresh() {
        let (dir, mut store, public) = ledger_of(5);
        let head = store.head().unwrap();
        log::save_anchor(store.writer().unwrap().lock(), Some(head), "c1").unwrap();
        let mut reader = Reader::open(dir.path(), public).unwrap();

        observe(&mut store, 100);
        let store = std::rc::Rc::new(std::cell::RefCell::new(store));
        let s = std::rc::Rc::clone(&store);
        let _guard = on_after_log_read(move || {
            let mut s = s.borrow_mut();
            observe(&mut s, 101);
            let head = s.head().unwrap();
            log::save_anchor(s.writer().unwrap().lock(), Some(head), "c2").unwrap();
        });
        let before = log::lines_read();
        let ledger = reader.refresh().unwrap();
        assert_eq!(ledger.changes().count(), 6);
        assert_eq!(
            log::lines_read() - before,
            1,
            "concurrent anchor update forced a whole read"
        );
        // The stamp was taken before op 7 was written, so the next refresh
        // reads only op 7 forward.
        let before = log::lines_read();
        assert_eq!(reader.refresh().unwrap().changes().count(), 7);
        assert_eq!(log::lines_read() - before, 1);
    }

    /// A TOCTOU mismatch on the marked prefix causes `active.stream` to retry
    /// from byte 0 without the mark. `read_at` must start that retry with
    /// fresh state instead of re-applying ops onto the half-mutated ledger,
    /// `invalid`, `past`, or `saw` from the aborted marked pass.
    #[test]
    fn a_read_at_recovers_cleanly_when_the_marked_prefix_changes_mid_read() {
        let dir = tempfile::tempdir().unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
        let public = key.verifying_key();
        let lock = log::Lock::take(dir.path()).unwrap();
        log::save_anchor(&lock, None, "c0").unwrap();
        let mut store = Store::open(lock, key.clone(), None).unwrap();
        for (pr, at) in [(1, 100), (2, 200), (3, 300)] {
            observe_at(&mut store, pr, at);
        }
        drop(store);

        // Reopen as writer to write the verified mark covering all 3 ops.
        let lock = log::Lock::take(dir.path()).unwrap();
        let store = Store::open(lock, key, None).unwrap();
        drop(store);
        assert!(log::Mark::load(dir.path()).is_some(), "expected mark file");

        let log_file = log::log_path(dir.path());
        let original = fs::read_to_string(&log_file).unwrap();
        let lines: Vec<&str> = original.lines().collect();
        assert_eq!(lines.len(), 3);
        let two_ops = format!("{}\n{}\n", lines[0], lines[1]);

        // Case 1: Truncate the active log in-place to 2 ops right after
        // `check_mark` confirms the 3-op mark. Pass 1 applies op 1 and op 2
        // then hits EOF short of `marked_len` and returns `Ok(None)`; pass 2
        // must replay from fresh state instead of failing with duplicate op 1.
        let path = log_file.clone();
        let replacement = two_ops.clone();
        let _guard = log::stream::tests::on_after_check_mark(move || {
            let mut f = fs::File::options()
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            std::io::Write::write_all(&mut f, replacement.as_bytes()).unwrap();
        });
        let ledger = read_at(dir.path(), &public, 200).unwrap();
        let prs: Vec<u64> = ledger.changes().map(|c| c.pr).collect();
        assert_eq!(prs, [1, 2]);

        // Restore full 3-op log so mark matches again.
        fs::write(&log_file, &original).unwrap();

        // Case 2: Same TOCTOU with `at = 150` so pass 1 applies op 1 and sees
        // op 2 past `at` (setting `past = true`) before aborting. Pass 2 must
        // start with `past = false` and fresh ledger, returning `[1]`.
        let path = log_file.clone();
        let replacement = two_ops;
        let _guard = log::stream::tests::on_after_check_mark(move || {
            let mut f = fs::File::options()
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            std::io::Write::write_all(&mut f, replacement.as_bytes()).unwrap();
        });
        let ledger = read_at(dir.path(), &public, 150).unwrap();
        let prs: Vec<u64> = ledger.changes().map(|c| c.pr).collect();
        assert_eq!(prs, [1]);
    }
}
