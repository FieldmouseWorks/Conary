//! Opening the op log for writing without verifying its prefix under the
//! writer lock.
//!
//! [`OpLog::prepare`] reads and verifies every complete line currently in the
//! log before the lock is taken, keeping a streaming BLAKE3 state over those
//! exact verified bytes. Once the caller holds the [`Lock`],
//! [`OpLog::open_prepared`] checks that the on-disk prefix still hashes to that
//! digest, then reads and verifies only the bytes appended since. Anything else
//! falls back to verifying from byte 0 under the lock.
//!
//! Both read the active log only: the ledger before it starts from the
//! newest checkpoint ([`Origin`]), and the locked open first finishes a
//! rotation another writer left half done ([`super::rotate::settle`]).
//!
//! [`Opening`] holds the lock before the mark is updated or any torn tail is
//! mended, so its caller can verify every anchor checkpoint against the
//! verified op IDs and save its anchor copy under the same lock before
//! [`Opening::finish`] commits and lets the lock go.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ed25519_dalek::{SigningKey, VerifyingKey};

use crate::id::OpId;
use crate::op::Op;

use super::active::{Active, Origin};
use super::manifest::{self, Manifest};
use super::stream::prefix_hasher;
use super::verified::{self, Mark};
use super::write::mend;
use super::{
    Anchor, Follow, LOG_FILE, Lock, LogError, OpLog, Tail, active, rotate, stream, sync_dir,
};

/// Whether the first `len` bytes of `file` hash to `expected` under BLAKE3.
/// Leaves `file` positioned at `len` when it returns `Ok(true)`.
pub(super) fn prefix_matches(
    file: &mut File,
    len: u64,
    expected: &blake3::Hash,
) -> io::Result<bool> {
    Ok(prefix_hasher(file, len, expected)?.is_some())
}

/// Complete lines of the log read and verified before taking the writer lock.
pub struct Prepared {
    key: VerifyingKey,
    /// The manifest's file, and the last op it seals, as it was read.
    stamp: manifest::Stamp,
    base: Option<Anchor>,
    /// The log's file, by its inode; `None` when there was none.
    ino: Option<u64>,
    /// The active log's ops, after the base.
    ids: Vec<OpId>,
    ops: Vec<Op>,
    /// Byte offset of the end of the last complete `\n`-terminated line verified.
    len: u64,
    /// Streaming BLAKE3 state over `0..len` (the exact bytes verified in `ops`).
    hasher: blake3::Hasher,
}

impl Prepared {
    /// What it verified, under which key, to follow the log forward from:
    /// `None` while it still holds its ops, which it vouches for only with
    /// them.
    pub(crate) fn into_follow(self) -> Option<(VerifyingKey, Follow)> {
        self.ops.is_empty().then_some((
            self.key,
            Follow {
                stamp: self.stamp,
                base: self.base,
                ino: self.ino,
                len: self.len,
                hasher: self.hasher,
                ids: self.ids,
                whole: true,
            },
        ))
    }

    /// What `follow` verified under `key`, to open the log from without
    /// reading it again: its ops already taken. `None` when it can't be read
    /// forward from.
    pub(crate) fn following(follow: Follow, key: VerifyingKey) -> Option<Self> {
        follow.whole.then_some(Self {
            key,
            stamp: follow.stamp,
            base: follow.base,
            ino: follow.ino,
            ids: follow.ids,
            ops: Vec::new(),
            len: follow.len,
            hasher: follow.hasher,
        })
    }
}

/// The log verified under its [`Lock`], before its verified mark is updated or
/// its tail is mended. Dropping it without calling [`Opening::finish`] leaves
/// the log and its mark untouched and lets the lock go.
pub struct Opening {
    lock: Lock,
    file: File,
    key: SigningKey,
    stamp: manifest::Stamp,
    base: Option<Anchor>,
    ids: Vec<OpId>,
    /// Ops to return from [`Opening::finish`]: every op when opening from byte
    /// 0 via [`OpLog::open_prepared`], or empty when a streaming caller already
    /// consumed them via [`OpLog::open_prepared_into`].
    ops: Vec<Op>,
    from: u64,
    total_len: u64,
    unterminated: Vec<u8>,
    tail: Tail,
    whole_len: usize,
    hasher: blake3::Hasher,
}

impl Opening {
    /// The writer lock held while opening.
    pub fn lock(&self) -> &Lock {
        &self.lock
    }

    /// Whether the verified log holds `anchor`.
    pub fn check(&self, anchor: Anchor) -> Result<(), LogError> {
        self.check_all(&[anchor])
    }

    /// Whether the verified log holds every one of `anchors`: each sealed
    /// segment that holds any read once.
    pub fn check_all(&self, anchors: &[Anchor]) -> Result<(), LogError> {
        active::check_anchors(
            &self.lock.dir,
            &self.key.verifying_key(),
            self.base,
            &self.ids,
            anchors,
        )
    }

    /// Updates the verified mark, mends any torn or unterminated tail, lets
    /// the writer lock go, and returns the open log with its ops.
    pub fn finish(mut self) -> Result<(OpLog, Vec<Op>), LogError> {
        let dir = self.lock.dir.clone();
        let current_mark = Mark::load(&dir);
        verified::keep_hash(
            &dir,
            self.whole_len,
            &self.hasher.finalize(),
            &self.key,
            current_mark,
        )?;
        let len = mend(&mut self.file, self.from, self.total_len, self.tail)?;
        // The hash goes on over what the file holds now, mended: an
        // unterminated last line was given its newline.
        if self.tail == Tail::Unterminated {
            self.hasher.update(&self.unterminated);
            self.hasher.update(b"\n");
        }
        drop(self.lock);
        Ok((
            OpLog {
                file: self.file,
                dir,
                key: self.key,
                base: self.base,
                stamp: self.stamp,
                ids: self.ids,
                len,
                hasher: self.hasher,
                held: None,
                poisoned: false,
                #[cfg(test)]
                fail_next_write: false,
                #[cfg(test)]
                crash_at: None,
            },
            self.ops,
        ))
    }
}

impl OpLog {
    /// Reads and verifies every complete line currently in the log at `dir`
    /// without taking the writer lock. Passing the result to
    /// [`OpLog::open_prepared`] once the lock is held then reads and verifies
    /// only what other writers appended since.
    pub fn prepare(dir: &Path, key: SigningKey) -> Result<Prepared, LogError> {
        let (mut prepared, ops) = Self::prepare_into(
            dir,
            key,
            |_| Ok(Vec::new()),
            |ops, op| {
                ops.push(op);
                Ok::<(), LogError>(())
            },
        )?;
        prepared.ops = ops;
        Ok(prepared)
    }

    /// Streams every complete line currently in the log at `dir` directly into
    /// a sink without buffering all ops in memory: the active log's, into the
    /// state `make_state` makes from where it starts.
    pub(crate) fn prepare_into<S, E: From<LogError>>(
        dir: &Path,
        key: SigningKey,
        mut make_state: impl FnMut(&Origin) -> Result<S, E>,
        mut on_op: impl FnMut(&mut S, Op) -> Result<(), E>,
    ) -> Result<(Prepared, S), E> {
        let verifying = key.verifying_key();
        active::settled(dir, || {
            // Load the mark before reading the log: one written after could
            // cover bytes past what we read.
            let mark = Mark::load(dir);
            let mut active = Active::open(dir, &verifying)?;
            let origin = active.origin(dir, &verifying);
            let ino = active.ino()?;
            // Leave any trailing bytes after the last newline for the locked
            // open: a concurrent writer may still be finishing that line, or
            // it may be a torn/unterminated tail that only the lock holder
            // can mend.
            let (streamed, hasher, (ids, state)) = active.stream(
                &verifying,
                mark.as_ref(),
                false,
                || Ok((Vec::new(), make_state(&origin)?)),
                |(ids, state), _, op| {
                    ids.push(op.id);
                    on_op(state, op)
                },
            )?;
            Ok((
                Prepared {
                    key: verifying,
                    stamp: active.stamp,
                    base: active.start.base,
                    ino,
                    ids,
                    ops: Vec::new(),
                    len: streamed.map_or(0, |s| s.whole_len),
                    hasher,
                },
                state,
            ))
        })
    }

    /// Opens (or starts) the log in `lock`'s directory under `lock`, reusing
    /// `prepared` when the file is unchanged up to its prepared offset and
    /// verifying only what was appended since. Nothing on disk is changed
    /// until [`Opening::finish`].
    pub fn open_prepared(
        prepared: Option<Prepared>,
        lock: Lock,
        key: SigningKey,
    ) -> Result<Opening, LogError> {
        let prepared_ops = prepared.as_ref().map(|p| p.ops.len()).unwrap_or(0);
        let mut carried = Vec::new();
        let prepared = prepared.map(|mut p| {
            carried = std::mem::take(&mut p.ops);
            p
        });
        let (mut opening, ops) = Self::open_prepared_into(
            prepared,
            lock,
            key,
            Some(carried),
            |_| Ok(Vec::with_capacity(prepared_ops)),
            |ops, op| {
                ops.push(op);
                Ok::<(), LogError>(())
            },
        )?;
        opening.ops = ops;
        Ok(opening)
    }

    /// Opens (or starts) the log in `lock`'s directory under `lock`, streaming
    /// verified ops directly into `state` (reusing `prepared_state` when
    /// `prepared` is valid, or building a fresh state via `make_state`, from
    /// where the active log starts, when reading it from byte 0).
    pub(crate) fn open_prepared_into<S, E: From<LogError>>(
        prepared: Option<Prepared>,
        lock: Lock,
        key: SigningKey,
        prepared_state: Option<S>,
        mut make_state: impl FnMut(&Origin) -> Result<S, E>,
        mut on_op: impl FnMut(&mut S, Op) -> Result<(), E>,
    ) -> Result<(Opening, S), E> {
        let dir = lock.dir.clone();
        let verifying = key.verifying_key();
        // What's sealed, and a rotation left half done finished, before
        // the active log is read.
        let stamp = manifest::stamp(&dir);
        let manifest = Manifest::load(&dir)?;
        let base = match &manifest {
            Some(m) => m.base(&verifying)?,
            None => None,
        };
        rotate::settle(&dir, manifest.as_ref(), base)?;
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(dir.join(LOG_FILE))
            .map_err(LogError::from)?;
        // The log and its entry, before any op in it is acknowledged: a
        // writer before this one may have failed to sync either.
        file.sync_all().map_err(LogError::from)?;
        sync_dir(&dir).map_err(LogError::from)?;

        let meta = file.metadata().map_err(LogError::from)?;
        let size = meta.len();

        // Reused only for the very file it was read from, no shorter, its
        // first bytes hashing as they did, and nothing sealed since: a log
        // replaced, cut short, edited or rotated is read again from its
        // start.
        if let (Some(mut p), Some(mut state)) = (prepared, prepared_state)
            && p.key == verifying
            && p.stamp == stamp
            && p.base == base
            && ((p.len == 0 && size == 0)
                || (p.len > 0
                    && p.ino == Some(meta.ino())
                    && size >= p.len
                    && prefix_matches(&mut file, p.len, &p.hasher.finalize())
                        .map_err(LogError::from)?))
        {
            let before = base.map_or(0, |b| b.seq) + p.ids.len();
            let parent = p.ids.last().copied().or(base.map(|b| b.op));
            let streamed = stream::stream_from(
                &mut file,
                &verifying,
                before,
                parent,
                &mut p.hasher,
                true,
                false,
                |_, op| {
                    p.ids.push(op.id);
                    on_op(&mut state, op)
                },
            )?;
            let whole_len = usize::try_from(p.len)
                .ok()
                .and_then(|n| {
                    usize::try_from(streamed.whole_len)
                        .ok()
                        .and_then(|t| n.checked_add(t))
                })
                .ok_or_else(|| LogError::Io(io::Error::other("op log length overflow")))?;
            return Ok((
                Opening {
                    lock,
                    file,
                    key,
                    stamp,
                    base,
                    ids: p.ids,
                    ops: Vec::new(),
                    from: p.len,
                    total_len: streamed.total_len,
                    unterminated: streamed.unterminated,
                    tail: streamed.tail,
                    whole_len,
                    hasher: p.hasher,
                },
                state,
            ));
        }

        let mark = Mark::load(&dir);
        let origin = Origin::new(&dir, &verifying, manifest.as_ref());
        let (streamed, hasher, (ids, state)) = stream::stream_whole(
            &mut file,
            &verifying,
            mark.as_ref(),
            base,
            true,
            || Ok((Vec::new(), make_state(&origin)?)),
            |(ids, state), _, op| {
                ids.push(op.id);
                on_op(state, op)
            },
        )?;
        let whole_len = usize::try_from(streamed.whole_len)
            .map_err(|_| LogError::Io(io::Error::other("op log length overflow")))?;
        Ok((
            Opening {
                lock,
                file,
                key,
                stamp,
                base,
                ids,
                ops: Vec::new(),
                from: 0,
                total_len: streamed.total_len,
                unterminated: streamed.unterminated,
                tail: streamed.tail,
                whole_len,
                hasher,
            },
            state,
        ))
    }
}
