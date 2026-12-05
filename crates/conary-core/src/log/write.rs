//! The log open for appending: [`OpLog`] and the [`Writer`] it hands out
//! under the ledger's lock.

use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use ed25519_dalek::{Signer, SigningKey, VerifyingKey};

use crate::id::OpId;
use crate::op::{Body, Op, Unsigned};

#[cfg(test)]
use super::rotate::Step;
use super::{Anchor, Lock, LogError, Tail, active, hex, manifest, stream};

/// The log, open for appending. It holds its directory's [`Lock`] only
/// while it writes ([`OpLog::writer`]), so other writers append between its
/// writes, and each time it takes the lock back it reads what they appended.
pub struct OpLog {
    pub(super) file: File,
    pub(super) dir: PathBuf,
    pub(super) key: SigningKey,
    /// The last op sealed ([`super::rotate`]), which the active log's
    /// first comes after.
    pub(super) base: Option<Anchor>,
    /// The manifest's file as this log last read it.
    pub(super) stamp: manifest::Stamp,
    /// The id of every op in the active log, in order: what an anchor is
    /// checked against without reading the log again.
    pub(super) ids: Vec<OpId>,
    /// The bytes of the active log read and verified: where another
    /// writer's ops start.
    pub(super) len: u64,
    /// BLAKE3 over those `len` bytes, kept in step from the bytes read,
    /// verified and written, never from the file read again: what a reader
    /// following the log goes on from ([`super::Follow`]), and what a
    /// rotation seals.
    pub(super) hasher: blake3::Hasher,
    /// The lock, while its caller holds it across writes ([`OpLog::hold`]).
    pub(super) held: Option<Lock>,
    pub(super) poisoned: bool,
    #[cfg(test)]
    pub(super) fail_next_write: bool,
    #[cfg(test)]
    pub(super) crash_at: Option<Step>,
}

/// Makes the file end on a whole line after verifying `total_len` bytes from
/// `from` on, and returns where it ends.
pub(super) fn mend(file: &mut File, from: u64, total_len: u64, tail: Tail) -> io::Result<u64> {
    let end = from + total_len;
    match tail {
        Tail::Whole => Ok(end),
        Tail::Unterminated => {
            file.write_all(b"\n")?;
            file.sync_data()?;
            Ok(end + 1)
        }
        Tail::Torn { at } => {
            // Never a recorded op: its append didn't finish, so nobody
            // was told it happened. Cutting it keeps the next line whole.
            let at = from + at;
            file.set_len(at)?;
            file.sync_all()?;
            Ok(at)
        }
    }
}

impl OpLog {
    /// Opens (or starts) the log in `lock`'s directory, verifies every op in
    /// it against `key` and, when there is one, the newest anchor its caller
    /// holds, and returns them with the log ready to append after them.
    /// Nothing in the file changes until it has verified. What verified is
    /// marked, so the next open checks only the signatures after it. The lock
    /// is let go once it's open: each write takes it again.
    pub fn open(
        lock: Lock,
        key: SigningKey,
        anchor: Option<Anchor>,
    ) -> Result<(Self, Vec<Op>), LogError> {
        let opening = Self::open_prepared(None, lock, key)?;
        if let Some(a) = anchor {
            opening.check(a)?;
        }
        opening.finish()
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        self.key.verifying_key()
    }

    /// The ledger's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The last op written, to anchor the log at.
    pub fn head(&self) -> Option<Anchor> {
        match self.ids.last() {
            Some(&op) => Some(Anchor {
                seq: self.base.map_or(0, |b| b.seq) + self.ids.len(),
                op,
            }),
            None => self.base,
        }
    }

    /// Whether the log holds every one of `anchors`: each sealed segment
    /// that holds any read once.
    fn check_all(&self, anchors: &[Anchor]) -> Result<(), LogError> {
        active::check_anchors(
            &self.dir,
            &self.key.verifying_key(),
            self.base,
            &self.ids,
            anchors,
        )
    }

    /// Takes the lock again, waiting for any other writer, and returns the
    /// ops other writers appended since this log last held it, verified as
    /// the ones after its head: only the bytes past what it read before are
    /// read, so a write never costs a read of the whole log. A log cut
    /// shorter than that, or whose next line isn't the op after the head, is
    /// refused. An append of this log's own that failed is reconciled here,
    /// the way opening the log reconciles one.
    pub fn writer(&mut self) -> Result<(Writer<'_>, Vec<Op>), LogError> {
        let lock = match self.held {
            Some(_) => None,
            None => Some(Lock::again(&self.dir)?),
        };
        let ops = self.catch_up()?;
        Ok((Writer { log: self, lock }, ops))
    }

    /// Takes the lock as [`OpLog::writer`] does and keeps it, every write
    /// made under it, until [`OpLog::release`] or the log is dropped. Held
    /// already, it reads nothing new. When what was appended can't be read,
    /// a lock this call took is let go.
    pub fn hold(&mut self) -> Result<Vec<Op>, LogError> {
        let took = self.held.is_none();
        if took {
            self.held = Some(Lock::again(&self.dir)?);
        }
        let ops = self.catch_up();
        if ops.is_err() && took {
            self.held = None;
        }
        ops
    }

    /// Lets the lock [`OpLog::hold`] took go.
    pub fn release(&mut self) {
        self.held = None;
    }

    /// Whether it holds the lock ([`OpLog::hold`]).
    pub fn holds(&self) -> bool {
        self.held.is_some()
    }

    fn catch_up(&mut self) -> Result<Vec<Op>, LogError> {
        let mut ops = Vec::new();
        // Before the file's size: a rotation cuts the active log after it
        // moves the manifest.
        if manifest::stamp(&self.dir) != self.stamp {
            ops = self.catch_up_sealed()?;
        }
        ops.extend(self.catch_up_active()?);
        Ok(ops)
    }

    fn catch_up_active(&mut self) -> Result<Vec<Op>, LogError> {
        let size = self.file.metadata()?.len();
        if size < self.len
            && let Some(head) = self.head()
        {
            return Err(LogError::Unanchored(head));
        }
        if size == self.len {
            self.poisoned = false;
            return Ok(Vec::new());
        }
        // Another writer's ops, before any is acknowledged: it may have
        // failed to sync them.
        self.file.sync_all()?;
        self.file.seek(SeekFrom::Start(self.len))?;
        let head = self.head();
        let mut hasher = self.hasher.clone();
        let mut ops = Vec::new();
        let streamed = stream::stream_from(
            &mut self.file,
            &self.key.verifying_key(),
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
        self.len = mend(&mut self.file, self.len, streamed.total_len, streamed.tail)?;
        // As the file holds them now, mended.
        if streamed.tail == Tail::Unterminated {
            hasher.update(&streamed.unterminated);
            hasher.update(b"\n");
        }
        self.hasher = hasher;
        self.ids.extend(ops.iter().map(|o| o.id));
        self.poisoned = false;
        Ok(ops)
    }
}

/// The log under its lock: what [`OpLog::writer`] returns. The lock goes
/// when it's dropped, unless the log holds it ([`OpLog::hold`]).
pub struct Writer<'a> {
    pub(super) log: &'a mut OpLog,
    /// The lock this writer took; none while the log holds its own.
    lock: Option<Lock>,
}

impl Writer<'_> {
    pub fn lock(&self) -> &Lock {
        self.lock
            .as_ref()
            .or(self.log.held.as_ref())
            .expect("a writer has the lock or its log holds it")
    }

    /// The last op written, to anchor the log at.
    pub fn head(&self) -> Option<Anchor> {
        self.log.head()
    }

    /// Whether its log holds the lock across writes ([`OpLog::hold`]),
    /// rather than this writer for its own.
    pub fn held(&self) -> bool {
        self.lock.is_none()
    }

    /// Whether the log holds `anchor`, as it stands under this lock.
    pub fn check(&self, anchor: Anchor) -> Result<(), LogError> {
        self.log.check_all(&[anchor])
    }

    /// Whether the log holds every one of `anchors`, as it stands under
    /// this lock.
    pub fn check_all(&self, anchors: &[Anchor]) -> Result<(), LogError> {
        self.log.check_all(anchors)
    }

    /// Appends one op after the last, signed, and returns it once it's on
    /// disk.
    pub fn append(&mut self, body: Body, at: i64) -> Result<Op, LogError> {
        let log = &mut *self.log;
        if log.poisoned {
            return Err(LogError::Poisoned);
        }
        let op = Unsigned {
            parent: log.head().map(|h| h.op),
            at,
            body,
        };
        let json = serde_json::to_string(&op).map_err(|e| LogError::Io(io::Error::other(e)))?;
        let id = OpId::of(json.as_bytes());
        let sig = log.key.sign(id.as_bytes());
        let line = format!(
            "{{\"id\":\"{id}\",\"sig\":\"{}\",\"op\":{json}}}\n",
            hex(&sig.to_bytes())
        );
        if let Err(e) = log.write_line(line.as_bytes()) {
            // The line may be on disk whole, in part or not at all, and only
            // reading it again, under the lock, can tell which.
            log.poisoned = true;
            return Err(e.into());
        }
        log.ids.push(id);
        log.len += line.len() as u64;
        log.hasher.update(line.as_bytes());
        Ok(Op { id, op })
    }
}

impl OpLog {
    /// Fails its next append partway, as a full disk would.
    #[cfg(test)]
    pub(crate) fn fail_next_write(&mut self) {
        self.fail_next_write = true;
    }

    fn write_line(&mut self, line: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        if std::mem::take(&mut self.fail_next_write) {
            // Half the line reaches the file, then the write fails.
            self.file.write_all(&line[..line.len() / 2])?;
            return Err(io::Error::other("injected"));
        }
        self.file.write_all(line)?;
        self.file.sync_data()
    }
}

