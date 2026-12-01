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
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ed25519_dalek::VerifyingKey;

use crate::id::OpId;
use crate::op::Op;

use super::open::{hash_prefix, prefix_matches};
use super::verified::Mark;
use super::{Anchor, LOG_FILE, LogError, OpLog, Tail, verify_split};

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
/// after its last, and the bytes they came from.
pub struct Step {
    pub ops: Vec<Op>,
    bytes: Vec<u8>,
}

impl Step {
    /// How many of the log's bytes it read past what was held: what the
    /// read cost besides proving the held ones the same.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

impl Follow {
    /// Reads the log at `dir` whole, as [`super::read_marked`] does (every
    /// op verified, a signature the mark vouches for in bytes unchanged
    /// since not again), and keeps what it read to follow it from. A torn
    /// last line is left out, as by every read.
    pub fn start(dir: &Path, key: &VerifyingKey) -> Result<(Self, Vec<Op>), LogError> {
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
                return Ok((none, Vec::new()));
            }
            Err(e) => return Err(e.into()),
        };
        let ino = file.metadata()?.ino();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let (whole, rest) = bytes.split_at(end);
        let (marked, hasher) = hash_prefix(whole, key, mark.as_ref());
        let (ops, tail) = verify_split(whole, rest, key, 0, None, marked)?;
        let follow = Self {
            ino: Some(ino),
            len: end as u64,
            hasher,
            ids: ops.iter().map(|o| o.id).collect(),
            whole: tail != Tail::Unterminated,
        };
        Ok((follow, ops))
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
                        bytes: Vec::new(),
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
        // `file` is at `len` now.
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        let end = tail.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let (whole, rest) = tail.split_at(end);
        // Validate any trailing bytes as a whole read does: a torn write waits,
        // corrupt bytes fail, and a complete unterminated op restarts.
        let (ops, kind) = verify_split(
            whole,
            rest,
            key,
            self.ids.len(),
            self.ids.last().copied(),
            0,
        )?;
        if kind == Tail::Unterminated {
            return Ok(Next::Restart);
        }
        tail.truncate(end);
        Ok(Next::Read(Step { ops, bytes: tail }))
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
        self.hasher.update(&step.bytes);
        self.len += step.bytes.len() as u64;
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
