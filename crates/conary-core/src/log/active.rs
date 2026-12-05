//! The active log, `ops.jsonl`: the ops after the last one sealed. Its first
//! op's parent is the newest checkpoint's op, and its seqs go on from it.
//!
//! A rotation renames the manifest into place before it cuts the active log
//! ([`super::rotate`]), so between the two, or after a writer stopped
//! between them, the log still starts where it did and holds ops the new
//! segment holds too. Only a writer, under the lock, cuts it; a reader
//! recognises it by where its first op comes after, checks the op at the
//! base is the sealed one, and leaves the rest of what was sealed out.
//!
//! Readers hold no lock, so a rotation can move the log under one. A read
//! that met that fails a check; [`settled`] reads again when the manifest or
//! the log's first line is another since the read began.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ed25519_dalek::VerifyingKey;
use serde::Deserialize;

use crate::id::OpId;
use crate::ledger::Ledger;
use crate::op::Op;

use super::manifest::{self, Manifest, Sealed};
use super::stream::{self, Streamed};
use super::verified::Mark;
use super::{Anchor, LOG_FILE, LogError, checkpoint, segment};

/// Where the active log's ops sit in the whole log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Start {
    /// The last op sealed, the newest checkpoint's: a reader's ops start
    /// after it.
    pub base: Option<Anchor>,
    /// What the file's first op comes after: the base, or an earlier
    /// segment's end while a rotation that sealed it hasn't cut it yet.
    pub file: Option<Anchor>,
}

impl Start {
    /// Whether op `seq`, `op`, is past the base, for a reader to take: one
    /// the segments hold too is left out, the base's own checked first.
    pub(crate) fn keeps(&self, seq: usize, op: &Op) -> Result<bool, LogError> {
        match self.base {
            Some(b) if seq < b.seq => Ok(false),
            Some(b) if seq == b.seq => {
                if op.id == b.op {
                    Ok(false)
                } else {
                    Err(LogError::Corrupt {
                        line: seq,
                        reason: "the active log's op isn't the one sealed there".into(),
                    })
                }
            }
            _ => Ok(true),
        }
    }

    /// Whether a read of the file, `streamed`, reached the base: one that
    /// stops short of it isn't the log the manifest seals.
    fn reached(&self, streamed: &Streamed) -> Result<(), LogError> {
        let read = self.file.map_or(0, |f| f.seq) + streamed.count;
        match self.base {
            Some(b) if read < b.seq => Err(LogError::Corrupt {
                line: read + 1,
                reason: "the active log stops before the op sealed last".into(),
            }),
            _ => Ok(()),
        }
    }
}

#[derive(Deserialize)]
struct First {
    op: FirstOp,
}

#[derive(Deserialize)]
struct FirstOp {
    parent: Option<OpId>,
}

/// The parent of the first op in `file`, when it has a whole first line
/// that reads; `file` is left at its start.
fn first_parent(file: &mut File) -> io::Result<Option<Option<OpId>>> {
    file.seek(SeekFrom::Start(0))?;
    let mut line = Vec::new();
    BufReader::new(&mut *file).read_until(b'\n', &mut line)?;
    file.seek(SeekFrom::Start(0))?;
    if !line.ends_with(b"\n") {
        return Ok(None);
    }
    Ok(serde_json::from_slice::<First>(&line)
        .ok()
        .map(|f| f.op.parent))
}

/// Where `file`, the active log, starts, given what's sealed: its first op
/// comes after the base, or after an earlier segment's end; anything else
/// isn't this log's.
pub(crate) fn start(
    file: &mut File,
    manifest: Option<&Manifest>,
    base: Option<Anchor>,
) -> Result<Start, LogError> {
    let unsealed = || LogError::Corrupt {
        line: base.map_or(1, |b| b.seq + 1),
        reason: "the active log doesn't start where a sealed segment ends".into(),
    };
    let file = match first_parent(file)? {
        None => base,
        Some(None) if base.is_none() => None,
        Some(None) => None,
        Some(Some(id)) if base.is_some_and(|b| b.op == id) => base,
        Some(Some(id)) => {
            let at = manifest.and_then(|m| m.boundary(id)).ok_or_else(unsealed)?;
            if base.is_none_or(|b| at.seq >= b.seq) {
                return Err(unsealed());
            }
            Some(at)
        }
    };
    Ok(Start { base, file })
}

/// The active log at a directory, opened for a read, with what's sealed
/// before it.
pub(crate) struct Active {
    /// The manifest's file as it was before it was read.
    pub stamp: manifest::Stamp,
    pub manifest: Option<Manifest>,
    pub start: Start,
    /// `None` when there's no `ops.jsonl`.
    pub file: Option<File>,
}

impl Active {
    /// Opens the active log at `dir`: the manifest first, its newest
    /// checkpoint's signature checked against `key`, then the log.
    pub(crate) fn open(dir: &Path, key: &VerifyingKey) -> Result<Self, LogError> {
        let stamp = manifest::stamp(dir);
        let manifest = Manifest::load(dir)?;
        let base = match &manifest {
            Some(m) => m.base(key)?,
            None => None,
        };
        let mut file = match File::open(dir.join(LOG_FILE)) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let start = match &mut file {
            Some(f) => start(f, manifest.as_ref(), base)?,
            None => Start { base, file: base },
        };
        Ok(Self {
            stamp,
            manifest,
            start,
            file,
        })
    }

    /// The newest checkpoint, which a reader's state starts from.
    pub(crate) fn origin<'a>(&self, dir: &'a Path, key: &'a VerifyingKey) -> Origin<'a> {
        Origin::new(dir, key, self.manifest.as_ref())
    }

    /// Streams the active log's ops past the base to `on_op`, verified as
    /// [`stream::stream_whole`] verifies them, `mark` honored; the read's
    /// summary is `None` when there's no log file.
    pub(crate) fn stream<S, E: From<LogError>>(
        &mut self,
        key: &VerifyingKey,
        mark: Option<&Mark>,
        include_tail: bool,
        mut make_state: impl FnMut() -> Result<S, E>,
        mut on_op: impl FnMut(&mut S, usize, Op) -> Result<(), E>,
    ) -> Result<(Option<Streamed>, blake3::Hasher, S), E> {
        let Some(file) = &mut self.file else {
            return Ok((None, blake3::Hasher::new(), make_state()?));
        };
        let start = self.start;
        let (streamed, hasher, state) = stream::stream_whole(
            file,
            key,
            mark,
            start.file,
            include_tail,
            make_state,
            |state, seq, op| {
                if start.keeps(seq, &op)? {
                    on_op(state, seq, op)
                } else {
                    Ok(())
                }
            },
        )?;
        start.reached(&streamed)?;
        Ok((Some(streamed), hasher, state))
    }

    /// The log file's inode, when there is one.
    pub(crate) fn ino(&self) -> Result<Option<u64>, LogError> {
        Ok(match &self.file {
            Some(f) => Some(f.metadata()?.ino()),
            None => None,
        })
    }
}

/// Where a read's state starts: an empty ledger, or a checkpoint's.
pub struct Origin<'a> {
    dir: &'a Path,
    key: &'a VerifyingKey,
    sealed: Option<Sealed>,
}

impl<'a> Origin<'a> {
    /// Where a read of the log at `dir` starts, with `manifest` sealing
    /// what came before: its newest checkpoint.
    pub(crate) fn new(dir: &'a Path, key: &'a VerifyingKey, manifest: Option<&Manifest>) -> Self {
        Self {
            dir,
            key,
            sealed: manifest.and_then(|m| m.checkpoints.last()).cloned(),
        }
    }

    /// Where a read of the log at `dir` as it stood at `at` starts: the
    /// newest checkpoint no op up to which was recorded past it
    /// ([`Manifest::checkpoint_by`]).
    pub fn at(dir: &'a Path, key: &'a VerifyingKey, manifest: Option<&Manifest>, at: i64) -> Self {
        Self {
            dir,
            key,
            sealed: manifest.and_then(|m| m.checkpoint_by(at)).cloned(),
        }
    }

    /// The op the ledger it gives stands at, the checkpoint's.
    pub fn head(&self) -> Option<Anchor> {
        self.sealed.as_ref().map(|s| Anchor {
            seq: s.header.seq,
            op: s.header.head_op_id,
        })
    }

    /// The ledger as it stood at the checkpoint, verified: its signature
    /// and its state's hash. Empty before anything was sealed.
    pub fn ledger(&self) -> Result<Ledger, LogError> {
        match &self.sealed {
            None => Ok(Ledger::default()),
            Some(sealed) => checkpoint::load(self.dir, sealed, self.key).map(Ledger::from_snapshot),
        }
    }
}

/// What a read of the active log saw of it: the manifest's file, and the
/// log's first line.
#[derive(PartialEq, Eq)]
struct Seen {
    manifest: manifest::Stamp,
    first: Option<blake3::Hash>,
}

fn seen(dir: &Path) -> Seen {
    let first = File::open(dir.join(LOG_FILE)).ok().and_then(|f| {
        let mut line = Vec::new();
        BufReader::new(f).read_until(b'\n', &mut line).ok()?;
        Some(blake3::hash(&line))
    });
    Seen {
        manifest: manifest::stamp(dir),
        first,
    }
}

/// How often a read is tried again after a rotation moved the log under it.
const TRIES: usize = 3;

/// Runs `read`, a read of the log at `dir` that holds no lock, again when it
/// failed and the log was rotated under it: the manifest moved, or the
/// active log's first line is another. A read that succeeds read one log
/// whole, as it was, and stands.
pub(crate) fn settled<T, E>(dir: &Path, mut read: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    let mut tries = 0;
    loop {
        let before = seen(dir);
        match read() {
            Err(_) if tries < TRIES && seen(dir) != before => tries += 1,
            done => return done,
        }
    }
}

/// The id of op `seq` in a log whose active part holds `ids` after `base`:
/// from them, or from the sealed segment that holds it.
pub(crate) fn op_at(
    dir: &Path,
    key: &VerifyingKey,
    base: Option<Anchor>,
    ids: &[OpId],
    seq: usize,
) -> Result<Option<OpId>, LogError> {
    let sealed = base.map_or(0, |b| b.seq);
    if seq > sealed {
        return Ok(ids.get(seq - sealed - 1).copied());
    }
    match base {
        Some(b) if seq == b.seq => Ok(Some(b.op)),
        _ if seq == 0 => Ok(None),
        _ => match Manifest::load(dir)? {
            Some(manifest) => segment::op_at(dir, key, &manifest, seq),
            None => Ok(None),
        },
    }
}

/// Every sealed op of the log at `dir` after `after`, in order, from the
/// segments `manifest` names, each vouched for by its checkpoint; the op at
/// `after` must be the one sealed there.
pub(crate) fn sealed_after<E: From<LogError>>(
    dir: &Path,
    key: &VerifyingKey,
    manifest: Option<&Manifest>,
    after: Option<Anchor>,
    mut sink: impl FnMut(usize, Op) -> Result<(), E>,
) -> Result<(), E> {
    let Some(manifest) = manifest else {
        return Ok(());
    };
    let seq = after.map_or(0, |a| a.seq);
    let from = manifest.segments.iter().position(|s| s.last_seq > seq);
    // The op at `after` when it's the last of a segment, which no segment
    // read from here holds.
    let before = match from {
        Some(i) => manifest.before(i),
        None => manifest.segments.last().map(|s| s.last_op_id),
    };
    if let Some(a) = after
        && manifest.segments.iter().any(|s| s.last_seq == a.seq)
        && before != Some(a.op)
    {
        return Err(LogError::Unanchored(a).into());
    }
    let Some(from) = from else {
        return Ok(());
    };
    segment::stream(
        dir,
        key,
        manifest,
        from,
        after,
        segment::Signatures::Sealed,
        &mut sink,
    )
}
