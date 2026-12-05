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

use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ed25519_dalek::VerifyingKey;

use crate::id::OpId;
use crate::op::Op;

use super::open::prefix_matches;
use super::stream;
use super::verified::Mark;
use super::{Anchor, LOG_FILE, LogError, OpLog, Tail};

/// What a reader verified of the log, to read it forward from.
#[derive(Clone)]
pub struct Follow {
    /// The log's file, by its inode; `None` when there was none.
    pub(super) ino: Option<u64>,
    /// Where its last whole line ends.
    pub(super) len: u64,
    /// BLAKE3 over the log's first `len` bytes, as verified.
    pub(super) hasher: blake3::Hasher,
    /// Every op's id, in order.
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
            || Ok(Vec::new()),
            |ops, op| {
                ops.push(op);
                Ok::<(), LogError>(())
            },
        )
    }

    /// Streams the log at `dir` whole directly into a sink built by
    /// `make_state`, keeping what was read to follow it forward from without
    /// buffering the file or every [`Op`] in memory.
    pub(crate) fn start_with<S, E: From<LogError>>(
        dir: &Path,
        key: &VerifyingKey,
        mut make_state: impl FnMut() -> Result<S, E>,
        mut on_op: impl FnMut(&mut S, Op) -> Result<(), E>,
    ) -> Result<(Self, S), E> {
        // The mark before the log: one written after could cover bytes past
        // what's read.
        let mark = Mark::load(dir);
        let mut file = match File::open(dir.join(LOG_FILE)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let none = Self {
                    ino: None,
                    len: 0,
                    hasher: blake3::Hasher::new(),
                    ids: Vec::new(),
                    whole: true,
                };
                return Ok((none, make_state()?));
            }
            Err(e) => return Err(LogError::from(e).into()),
        };
        let ino = file.metadata().map_err(LogError::from)?.ino();
        let (streamed, hasher, (ids, state)) = stream::stream_whole(
            &mut file,
            key,
            mark.as_ref(),
            true,
            || Ok((Vec::new(), make_state()?)),
            |(ids, state), _, op| {
                ids.push(op.id);
                on_op(state, op)
            },
        )?;
        let follow = Self {
            ino: Some(ino),
            len: streamed.whole_len,
            hasher,
            ids,
            whole: streamed.tail != Tail::Unterminated,
        };
        Ok((follow, state))
    }

    /// Reads what was appended to the log at `dir` since this was current,
    /// once it has proved what it holds is still the log's first bytes.
    pub fn next(&self, dir: &Path, key: &VerifyingKey) -> Result<Next, LogError> {
        if !self.whole {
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
        let streamed = stream::stream_from(
            &mut file,
            key,
            self.ids.len(),
            self.ids.last().copied(),
            &mut hasher,
            true,
            |_, op| {
                ops.push(op);
                Ok::<(), LogError>(())
            },
        )?;
        if streamed.tail == Tail::Unterminated {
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

    /// Whether what this already holds satisfies `anchor`.
    pub(crate) fn holds_at(&self, anchor: Anchor) -> Result<(), LogError> {
        let at = anchor
            .seq
            .checked_sub(1)
            .and_then(|i| self.ids.get(i))
            .copied();
        anchor.found(at)
    }

    /// Whether the log, with `step` after what this holds, holds `anchor`.
    pub fn holds(&self, step: &Step, anchor: Anchor) -> Result<(), LogError> {
        let at = anchor.seq.checked_sub(1).and_then(|i| {
            self.ids
                .get(i)
                .copied()
                .or_else(|| step.ops.get(i - self.ids.len()).map(|o| o.id))
        });
        anchor.found(at)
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

    /// How many ops it holds.
    pub fn ops(&self) -> usize {
        self.ids.len()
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
