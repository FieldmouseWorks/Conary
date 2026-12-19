//! Bringing `ledger-index.db` up to the log: a full rebuild, seeded from the
//! newest signed checkpoint when one exists then streaming the active log
//! through [`ScratchLedger`], or an incremental catch-up from where the index
//! stopped.
//!
//! The index records where it stopped as the active log's base (the last
//! op sealed when it read it), the bytes of the active log it read and
//! their hash, and its head. A catch-up after a rotation reads the ops
//! sealed since its head from their segments, then the new active log from
//! its start, so an op at a segment's edge is indexed once, neither lost
//! nor read twice.
//!
//! The `ops` table holds only the ops after the base, those of the active
//! log: the sealed ones are applied but not listed, and an anchor at or
//! below the base is found through the manifest and its segments.

use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ed25519_dalek::VerifyingKey;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use crate::id::OpId;
use crate::ledger::Invalid;
use crate::log::active::{self, Active};
use crate::log::stream::{self, prefix_hasher};
use crate::log::{self, Anchor, LogError, Manifest, Mark, Tail};
use crate::op::Op;

use super::IndexError;
use super::apply::{ScratchLedger, check_anchor_in_db};
use super::schema::{self, Meta, Stamp, clear_tables, verifying_key_hex, write_meta};
use super::seed::seed_from_checkpoint;

/// Ops as they're indexed in one transaction: each applied, and inserted
/// into `ops` when it's after the base.
struct Indexer<'t> {
    tx: &'t Transaction<'t>,
    base: Option<Anchor>,
    scratch: ScratchLedger,
    invalid: Option<(OpId, Invalid)>,
    head: Option<Anchor>,
}

impl<'t> Indexer<'t> {
    fn new(
        tx: &'t Transaction<'t>,
        base: Option<Anchor>,
        head: Option<Anchor>,
    ) -> Result<Self, IndexError> {
        Ok(Self {
            tx,
            base,
            scratch: ScratchLedger::open(tx)?,
            invalid: None,
            head,
        })
    }

    fn take(&mut self, seq: usize, op: Op) -> Result<(), IndexError> {
        if seq > self.base.map_or(0, |b| b.seq) {
            insert_op(self.tx, seq, &op)?;
        }
        if self.invalid.is_none() {
            match self.scratch.apply_op(self.tx, &op)? {
                Err(e) => self.invalid = Some((op.id, e)),
                Ok(()) => self.scratch.maybe_evict(self.tx)?,
            }
        }
        self.head = Some(Anchor { seq, op: op.id });
        Ok(())
    }

    /// Streams the active log's ops past its base into the index. A read
    /// never starts again ([`stream::stream_whole`]), so nothing indexed
    /// has to be taken back but by the whole transaction.
    fn take_active(
        &mut self,
        active: &mut Active,
        key: &VerifyingKey,
        mark: Option<&Mark>,
    ) -> Result<(Option<stream::Streamed>, blake3::Hasher), IndexError> {
        let (streamed, hasher, ()) =
            active.stream(key, mark, true, || Ok(()), |_, seq, op| self.take(seq, op))?;
        Ok((streamed, hasher))
    }

    /// Writes what was indexed, and the meta saying where it stopped,
    /// unless an op didn't apply.
    fn finish(
        mut self,
        ledger_dir: &Path,
        key: &VerifyingKey,
        stamp: Stamp,
        anchor: Option<Anchor>,
        manifest: Option<&Manifest>,
        active: Option<(&stream::Streamed, blake3::Hasher)>,
    ) -> Result<Result<(), IndexError>, IndexError> {
        self.scratch.flush_dirty(self.tx)?;
        let base = self.base;
        if let Err(e) = check_anchor_in_db(self.tx, ledger_dir, key, base, manifest, anchor) {
            return Ok(Err(e));
        }
        if let Some((id, e)) = self.invalid {
            return Ok(Err(IndexError::Invalid(format!(
                "op {id} in the log doesn't apply: {e}"
            ))));
        }
        let (log_len, log_whole, prefix_blake3) = match active {
            Some((streamed, hasher)) => (
                streamed.whole_len,
                streamed.tail != Tail::Unterminated,
                *hasher.finalize().as_bytes(),
            ),
            None => (0, true, *blake3::hash(b"").as_bytes()),
        };
        write_meta(
            self.tx,
            &Meta {
                verifying_key: verifying_key_hex(key),
                stamp,
                log_len,
                log_whole,
                prefix_blake3,
                base_seq: base.map_or(0, |b| b.seq as u64),
                base_op_id: base.map(|b| b.op),
                head_seq: self.head.map_or(0, |h| h.seq as u64),
                head_op_id: self.head.map(|h| h.op),
                anchor_seq: anchor.map(|a| a.seq as u64),
                anchor_op_id: anchor.map(|a| a.op),
                complete: true,
            },
        )?;
        Ok(Ok(()))
    }
}

/// Rebuilds the entire index inside a single `IMMEDIATE` transaction: seeded
/// from the newest signed checkpoint when anything is sealed (never replaying
/// sealed segments on a corrupt or missing checkpoint), then streaming the
/// active log while honoring its `Mark`. A rotation under the read reads it
/// again.
pub(crate) fn rebuild_full(
    conn: &mut Connection,
    ledger_dir: &Path,
    key: &VerifyingKey,
) -> Result<(), IndexError> {
    active::settled(ledger_dir, || rebuild_once(conn, ledger_dir, key))
}

fn rebuild_once(
    conn: &mut Connection,
    ledger_dir: &Path,
    key: &VerifyingKey,
) -> Result<(), IndexError> {
    #[cfg(test)]
    REBUILDS.set(REBUILDS.get() + 1);
    // The stamp, then the anchor and mark, before the log (matches
    // reader::whole).
    let stamp = schema::stamp(ledger_dir);
    let anchor = log::load_anchor(ledger_dir)?;
    let mark = Mark::load(ledger_dir);
    let mut active = Active::open(ledger_dir, key)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    clear_tables(&tx)?;
    let base = active.start.base;
    if let Some(sealed) = active.manifest.as_ref().and_then(|m| m.checkpoints.last()) {
        seed_from_checkpoint(&tx, ledger_dir, sealed, key)?;
    }
    let mut indexer = Indexer::new(&tx, base, base)?;
    let (streamed, hasher) = indexer.take_active(&mut active, key, mark.as_ref())?;
    indexer.finish(
        ledger_dir,
        key,
        stamp,
        anchor,
        active.manifest.as_ref(),
        streamed.as_ref().map(|s| (s, hasher)),
    )??;
    tx.commit()?;
    Ok(())
}

pub(crate) enum Incremental {
    Applied,
    NeedsRebuild,
}

/// Attempts an incremental catch-up from where `meta` stopped: the ops
/// sealed since, when a rotation moved the manifest, then the active log
/// from `meta.log_len` to EOF. Returns `Ok(Incremental::NeedsRebuild)`
/// whenever the log was replaced, shrunk, edited in prefix, ended on an
/// unterminated op, or failed any check that a full rebuild must decide.
pub(crate) fn try_incremental(
    conn: &mut Connection,
    ledger_dir: &Path,
    key: &VerifyingKey,
    now_stamp: Stamp,
    meta: &Meta,
) -> Result<Incremental, IndexError> {
    if !meta.log_whole {
        return Ok(Incremental::NeedsRebuild);
    }
    let base = meta.base_op_id.map(|op| Anchor {
        seq: meta.base_seq as usize,
        op,
    });
    if now_stamp.manifest != meta.stamp.manifest {
        let now = log::Manifest::load(ledger_dir, key)?
            .as_ref()
            .and_then(log::Manifest::base);
        if now != base {
            return sealed_since(conn, ledger_dir, key, now_stamp, meta);
        }
    }
    let anchor = log::load_anchor(ledger_dir)?;
    let log_path = log::log_path(ledger_dir);
    let mut file = match File::open(&log_path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if meta.stamp.log.is_some() || meta.log_len > 0 {
                return Ok(Incremental::NeedsRebuild);
            }
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            check_anchor_in_db(&tx, ledger_dir, key, base, None, anchor)?;
            let updated = Meta {
                stamp: now_stamp,
                anchor_seq: anchor.map(|a| a.seq as u64),
                anchor_op_id: anchor.map(|a| a.op),
                ..meta.clone()
            };
            write_meta(&tx, &updated)?;
            tx.commit()?;
            return Ok(Incremental::Applied);
        }
        Err(e) => return Err(LogError::from(e).into()),
    };

    let file_meta = file.metadata().map_err(LogError::from)?;
    let ino = file_meta.ino();
    let size = file_meta.len();

    // Same inode check (or initial empty log that now exists on disk).
    if let Some(prev_log) = meta.stamp.log {
        if prev_log.ino != ino || size < meta.log_len {
            return Ok(Incremental::NeedsRebuild);
        }
    } else if meta.log_len > 0 {
        return Ok(Incremental::NeedsRebuild);
    }

    let expected_hash = blake3::Hash::from_bytes(meta.prefix_blake3);
    let Some(mut hasher) =
        prefix_hasher(&mut file, meta.log_len, &expected_hash).map_err(LogError::from)?
    else {
        return Ok(Incremental::NeedsRebuild);
    };

    // Stream only newly appended bytes `meta.log_len..EOF` inside one
    // IMMEDIATE transaction. Any error rolls back and falls back to full rebuild.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut scratch = ScratchLedger::open(&tx)?;
    let before = usize::try_from(meta.head_seq)
        .map_err(|_| IndexError::Log(LogError::Io(io::Error::other("op sequence overflow"))))?;
    let mut invalid: Option<(OpId, Invalid)> = None;

    let streamed = match stream::stream_from(
        &mut file,
        key,
        before,
        meta.head_op_id,
        &mut hasher,
        true,
        |seq, op| {
            insert_op(&tx, seq, &op)?;
            if invalid.is_none() {
                if let Err(e) = scratch.apply_op(&tx, &op)? {
                    invalid = Some((op.id, e));
                } else {
                    scratch.maybe_evict(&tx)?;
                }
            }
            Ok::<(), IndexError>(())
        },
    ) {
        Ok(s) => s,
        Err(IndexError::Log(_)) => return Ok(Incremental::NeedsRebuild),
        Err(e) => return Err(e),
    };

    if streamed.tail == Tail::Unterminated {
        return Ok(Incremental::NeedsRebuild);
    }

    scratch.flush_dirty(&tx)?;
    // A rotation since the stamp was taken may have cut what was read.
    if check_anchor_in_db(&tx, ledger_dir, key, base, None, anchor).is_err()
        || invalid.is_some()
        || schema::stamp(ledger_dir).manifest != now_stamp.manifest
    {
        return Ok(Incremental::NeedsRebuild);
    }

    let new_meta = Meta {
        stamp: now_stamp,
        log_len: meta.log_len + streamed.whole_len,
        log_whole: true,
        prefix_blake3: *hasher.finalize().as_bytes(),
        head_seq: meta.head_seq + streamed.count as u64,
        head_op_id: streamed.last,
        anchor_seq: anchor.map(|a| a.seq as u64),
        anchor_op_id: anchor.map(|a| a.op),
        complete: true,
        ..meta.clone()
    };
    write_meta(&tx, &new_meta)?;
    tx.commit()?;
    Ok(Incremental::Applied)
}

/// Catches up across a rotation: the ops sealed after the index's head,
/// from their segments, then the new active log whole. Anything that
/// doesn't hold, the head not sealed among them included, is left to a
/// full rebuild.
fn sealed_since(
    conn: &mut Connection,
    ledger_dir: &Path,
    key: &VerifyingKey,
    now_stamp: Stamp,
    meta: &Meta,
) -> Result<Incremental, IndexError> {
    let head = meta.head_op_id.map(|op| Anchor {
        seq: meta.head_seq as usize,
        op,
    });
    let anchor = log::load_anchor(ledger_dir)?;
    let mark = Mark::load(ledger_dir);
    let caught = (|| {
        let mut active = Active::open(ledger_dir, key)?;
        let base = active.start.base;
        if head.map_or(0, |h| h.seq) > base.map_or(0, |b| b.seq) {
            return Err(IndexError::Log(LogError::Sealed {
                what: "manifest.json".into(),
                reason: "it seals less than the index read".into(),
            }));
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // The ops sealed since are no longer after the base.
        tx.execute(
            "DELETE FROM ops WHERE seq <= ?1",
            [base.map_or(0, |b| b.seq) as i64],
        )?;
        let mut indexer = Indexer::new(&tx, base, head)?;
        active::sealed_after(
            ledger_dir,
            key,
            active.manifest.as_ref(),
            head,
            |seq, op| indexer.take(seq, op),
        )?;
        let (streamed, hasher) = indexer.take_active(&mut active, key, mark.as_ref())?;
        if schema::stamp(ledger_dir).manifest != now_stamp.manifest {
            return Err(IndexError::Log(LogError::Sealed {
                what: "manifest.json".into(),
                reason: "a rotation moved it while the log was read".into(),
            }));
        }
        indexer.finish(
            ledger_dir,
            key,
            now_stamp,
            anchor,
            None,
            streamed.as_ref().map(|s| (s, hasher)),
        )??;
        tx.commit()?;
        Ok::<(), IndexError>(())
    })();
    match caught {
        Ok(()) => Ok(Incremental::Applied),
        Err(IndexError::Sqlite(e)) => Err(IndexError::Sqlite(e)),
        Err(_) => Ok(Incremental::NeedsRebuild),
    }
}

fn insert_op(tx: &Transaction<'_>, seq: usize, op: &Op) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached("INSERT INTO ops (seq, op_id, at) VALUES (?1, ?2, ?3)")?;
    stmt.execute(params![seq as i64, op.id.to_string(), op.op.at])?;
    Ok(())
}

#[cfg(test)]
thread_local! {
    static REBUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many full rebuilds this thread started.
#[cfg(test)]
pub(super) fn rebuilds() -> usize {
    REBUILDS.get()
}
