//! Following the log forward: a reader that keeps what it verified reads
//! only what was appended since, and starts again from the beginning when
//! what it holds may no longer be the log's.
//!
//! What it verified it keeps as the BLAKE3 hash of those exact bytes, the
//! log's file (its inode), and every op's id. Before it trusts any of it
//! again it proves the bytes are the same: the path is still that file, it
//! hasn't shrunk, and its first bytes hash as they did. Anything else is
//! [`Next::Restart`]: a log replaced (a restore, a rename), cut short (a
//! rollback), or edited in place, whatever its size. Only then are the bytes
//! appended since read, and each of their lines verified as a whole read
//! verifies it, chain and signature, with no mark to skip one.
//!
//! It holds no lock: a line still being written is left for the next read,
//! never mended, which is the writer's under the lock. It takes whole lines
//! only, so what it holds always ends where a line does.
//!
//! It follows the active log only. A rotation since ([`super::rotate`]),
//! which moves the manifest, is [`Next::Restart`] too: the read whole starts
//! from the new checkpoint.

use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ed25519_dalek::VerifyingKey;

use crate::id::OpId;
use crate::op::Op;

use super::active::{self, Active, Origin};
use super::manifest;
use super::open::prefix_matches;
use super::stream;
use super::verified::Mark;
use super::{Anchor, LOG_FILE, LogError, OpLog, Tail};

/// What a reader verified of the log, to read it forward from.
#[derive(Clone)]
pub struct Follow {
    /// The manifest's file as it was read, and the last op it seals.
    pub(super) stamp: manifest::Stamp,
    pub(super) base: Option<Anchor>,
    /// The log's file, by its inode; `None` when there was none.
    pub(super) ino: Option<u64>,
    /// Where its last whole line ends.
    pub(super) len: u64,
    /// BLAKE3 over the log's first `len` bytes, as verified.
    pub(super) hasher: blake3::Hasher,
    /// The id of every op in the active log after the base, in order.
    pub(super) ids: Vec<OpId>,
    /// Whether it can be read forward from: not when the last op read was a
    /// whole one with no newline after it, which a forward read, taking
    /// whole lines only, would read again.
    pub(super) whole: bool,
}

/// What reading forward found.
pub enum Next {
    /// What it holds may not be the log's any more: start again from the
    /// beginning.
    Restart,
    /// The ops appended since, verified, not yet taken ([`Follow::take`]).
    Read(Step),
}

/// Ops appended since a [`Follow`] was last current, verified as the ones
/// after its last, and the running hash and byte count they advance it by.
pub struct Step {
    pub ops: Vec<Op>,
    byte_len: usize,
    hasher: Box<blake3::Hasher>,
}

impl Step {
    /// How many of the log's bytes it read past what was held: what the
    /// read cost besides proving the held ones the same.
    pub fn len(&self) -> usize {
        self.byte_len
    }

    pub fn is_empty(&self) -> bool {
        self.byte_len == 0
    }
}

impl Follow {
    /// Reads the log at `dir` whole, as [`super::read_marked`] does (every
    /// op verified, a signature the mark vouches for in bytes unchanged
    /// since not again), and keeps what it read to follow it from. A torn
    /// last line is left out, as by every read.
    pub fn start(dir: &Path, key: &VerifyingKey) -> Result<(Self, Vec<Op>), LogError> {
        Self::start_with(
            dir,
            key,
            |_| Ok(Vec::new()),
            |ops, op| {
                ops.push(op);
                Ok::<(), LogError>(())
            },
        )
    }

    /// Streams the log at `dir` whole directly into a sink built by
    /// `make_state`, keeping what was read to follow it forward from without
    /// buffering the file or every [`Op`] in memory: the active log's ops,
    /// into a state made from the newest checkpoint.
    pub(crate) fn start_with<S, E: From<LogError>>(
        dir: &Path,
        key: &VerifyingKey,
        mut make_state: impl FnMut(&Origin) -> Result<S, E>,
        mut on_op: impl FnMut(&mut S, Op) -> Result<(), E>,
    ) -> Result<(Self, S), E> {
        active::settled(dir, || {
            // The mark before the log: one written after could cover bytes
            // past what's read.
            let mark = Mark::load(dir);
            let mut active = Active::open(dir, key)?;
            let origin = active.origin(dir, key);
            let ino = active.ino()?;
            let (streamed, hasher, (ids, state)) = active.stream(
                key,
                mark.as_ref(),
                true,
                || Ok((Vec::new(), make_state(&origin)?)),
                |(ids, state), _, op| {
                    ids.push(op.id);
                    on_op(state, op)
                },
            )?;
            let follow = Self {
                stamp: active.stamp,
                base: active.start.base,
                ino,
                len: streamed.as_ref().map_or(0, |s| s.whole_len),
                hasher,
                ids,
                whole: streamed.is_none_or(|s| s.tail != Tail::Unterminated),
            };
            Ok((follow, state))
        })
    }

    /// Reads what was appended to the log at `dir` since this was current,
    /// once it has proved what it holds is still the log's first bytes.
    pub fn next(&self, dir: &Path, key: &VerifyingKey) -> Result<Next, LogError> {
        if !self.whole || manifest::stamp(dir) != self.stamp {
            return Ok(Next::Restart);
        }
        let mut file = match File::open(dir.join(LOG_FILE)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(match self.ino {
                    None => Next::Read(Step {
                        ops: Vec::new(),
                        byte_len: 0,
                        hasher: Box::new(self.hasher.clone()),
                    }),
                    Some(_) => Next::Restart,
                });
            }
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        if self.ino != Some(meta.ino()) || meta.len() < self.len {
            return Ok(Next::Restart);
        }
        if !prefix_matches(&mut file, self.len, &self.hasher.finalize())? {
            return Ok(Next::Restart);
        }
        // `file` is at `len` now. Stream only newly appended lines.
        let mut hasher = self.hasher.clone();
        let mut ops = Vec::new();
        let head = self.head();
        let streamed = stream::stream_from(
            &mut file,
            key,
            head.map_or(0, |h| h.seq),
            head.map(|h| h.op),
            &mut hasher,
            true,
            false,
            |_, op| {
                ops.push(op);
                Ok::<(), LogError>(())
            },
        )?;
        // A rotation since this read began may have cut what it read.
        if streamed.tail == Tail::Unterminated || manifest::stamp(dir) != self.stamp {
            return Ok(Next::Restart);
        }
        let byte_len = usize::try_from(streamed.whole_len)
            .map_err(|_| LogError::Io(io::Error::other("op log length overflow")))?;
        Ok(Next::Read(Step {
            ops,
            byte_len,
            hasher: Box::new(hasher),
        }))
    }

    /// The last op it holds.
    fn head(&self) -> Option<Anchor> {
        match self.ids.last() {
            Some(&op) => Some(Anchor {
                seq: self.ops(),
                op,
            }),
            None => self.base,
        }
    }

    /// Whether what this already holds satisfies `anchor`: an op sealed
    /// before it is read from its segment in `dir`.
    pub(crate) fn holds_at(
        &self,
        dir: &Path,
        key: &VerifyingKey,
        anchor: Anchor,
    ) -> Result<(), LogError> {
        active::check_anchors(dir, key, self.base, &self.ids, &[anchor])
    }

    /// Whether the log, with `step` after what this holds, holds `anchor`.
    pub fn holds(
        &self,
        dir: &Path,
        key: &VerifyingKey,
        step: &Step,
        anchor: Anchor,
    ) -> Result<(), LogError> {
        match anchor.seq.checked_sub(self.ops() + 1) {
            Some(i) => anchor.found(step.ops.get(i).map(|o| o.id)),
            None => self.holds_at(dir, key, anchor),
        }
    }

    /// Takes `step` as read: this is current to its end.
    pub fn take(&mut self, step: &Step) {
        self.hasher = (*step.hasher).clone();
        self.len += step.byte_len as u64;
        self.ids.extend(step.ops.iter().map(|o| o.id));
    }

    /// Reads nothing forward from here again: the next read is whole. For a
    /// reader whose ops past this didn't all apply.
    pub fn forget(&mut self) {
        self.whole = false;
    }

    /// How many ops it holds, those sealed before the active log's
    /// included.
    pub fn ops(&self) -> usize {
        self.base.map_or(0, |b| b.seq) + self.ids.len()
    }

    /// What a writer's `log` read, verified and wrote, to follow it from:
    /// its own appends and those it caught up on, hashed as it took them.
    /// `None` when an append of its failed partway, so the file may not end
    /// where it thinks.
    pub(crate) fn from_log(log: OpLog) -> Option<Self> {
        if log.poisoned {
            return None;
        }
        let ino = log.file.metadata().ok()?.ino();
        Some(Self {
            stamp: log.stamp,
            base: log.base,
            ino: Some(ino),
            len: log.len,
            hasher: log.hasher,
            ids: log.ids,
            whole: true,
        })
    }
}

#[cfg(test)]
mod tests;
