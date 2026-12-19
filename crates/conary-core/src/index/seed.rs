//! Streaming checkpoint seeding for full `ledger-index.db` rebuilds.
//!
//! Reads the newest signed checkpoint through [`log::checkpoint::load_with`]
//! and [`SnapshotSeed`], writing each change, outside record, train, and
//! candidate straight into SQLite inside the caller's open transaction and
//! dropping it immediately so peak live memory stays bounded to one record
//! (plus the compact `seen` and `candidate_seqs` ID maps).

use std::collections::HashMap;
use std::path::Path;

use ed25519_dalek::VerifyingKey;
use rusqlite::Transaction;

use crate::id::{CandidateId, ChangeId, OpId};
use crate::ledger::snapshot::{SnapshotSeed, SnapshotSink};
use crate::ledger::{Candidate, Change, Outside, Train};
use crate::log::{self, LogError, Sealed};
use crate::op::Repo;

use super::IndexError;
use super::apply::{write_candidate, write_change, write_outside, write_train};

/// Seeds freshly cleared index tables from the signed checkpoint `sealed`.
///
/// The checkpoint's signature, manifest header, and full uncompressed state
/// BLAKE3 are verified before `Ok(())` is returned; any failure (missing or
/// corrupt checkpoint, hash mismatch, schema/order mismatch, or SQLite error)
/// returns an error so the caller rolls back the transaction without ever
/// falling back to replaying sealed segments.
pub(super) fn seed_from_checkpoint(
    tx: &Transaction<'_>,
    ledger_dir: &Path,
    sealed: &Sealed,
    key: &VerifyingKey,
) -> Result<(), IndexError> {
    let mut index_seed = IndexSeed {
        tx,
        sealed,
        change_orders: HashMap::new(),
        candidate_seqs: HashMap::new(),
        next_candidate_seq: 1,
        next_outside_ord: 1,
        head_checked: false,
    };
    let mut sink_err = None;
    let parsed = log::checkpoint::load_with(
        ledger_dir,
        sealed,
        key,
        SnapshotSeed {
            sink: &mut index_seed,
            err: &mut sink_err,
        },
    )?;
    if let Err(serde_err) = parsed {
        return Err(match sink_err {
            Some(err) => err,
            None => IndexError::Log(LogError::Sealed {
                what: sealed.file.clone(),
                reason: format!("its state doesn't read: {serde_err}"),
            }),
        });
    }
    index_seed.finish()
}

struct IndexSeed<'t, 's> {
    tx: &'t Transaction<'t>,
    sealed: &'s Sealed,
    change_orders: HashMap<ChangeId, i64>,
    candidate_seqs: HashMap<CandidateId, i64>,
    next_candidate_seq: i64,
    next_outside_ord: i64,
    head_checked: bool,
}

impl IndexSeed<'_, '_> {
    fn bad(&self, reason: impl Into<String>) -> IndexError {
        IndexError::Log(LogError::Sealed {
            what: self.sealed.file.clone(),
            reason: reason.into(),
        })
    }

    fn finish(self) -> Result<(), IndexError> {
        if !self.head_checked {
            return Err(self.bad("its state is missing head"));
        }
        if !self.change_orders.is_empty() {
            return Err(self.bad(format!(
                "{} changes in seen are missing from changes",
                self.change_orders.len()
            )));
        }
        if !self.candidate_seqs.is_empty() {
            return Err(self.bad(format!(
                "{} candidates in trains are missing from candidates",
                self.candidate_seqs.len()
            )));
        }
        Ok(())
    }
}

impl SnapshotSink for IndexSeed<'_, '_> {
    type Error = IndexError;

    fn on_head(&mut self, head: Option<OpId>) -> Result<(), Self::Error> {
        let expected = Some(self.sealed.header.head_op_id);
        if head != expected {
            return Err(self.bad(format!(
                "its state head ({head:?}) doesn't match its signed header ({expected:?})"
            )));
        }
        self.head_checked = true;
        Ok(())
    }

    fn on_seen(&mut self, seen: Vec<ChangeId>) -> Result<(), Self::Error> {
        self.change_orders.reserve(seen.len());
        for (idx, id) in seen.into_iter().enumerate() {
            if self.change_orders.insert(id, (idx + 1) as i64).is_some() {
                return Err(self.bad(format!("change {id} appears twice in seen")));
            }
        }
        Ok(())
    }

    fn on_change(&mut self, change: Change) -> Result<(), Self::Error> {
        let Some(seq_order) = self.change_orders.remove(&change.id) else {
            return Err(self.bad(format!("change {} isn't in seen", change.id)));
        };
        write_change(
            self.tx,
            seq_order,
            &change,
            (0, 0, 0),
            true,
            change.intent.is_some(),
            false,
        )
    }

    fn on_outside(&mut self, outside: Outside) -> Result<(), Self::Error> {
        let ord = self.next_outside_ord;
        self.next_outside_ord += 1;
        write_outside(self.tx, ord, &outside)
    }

    fn on_train(&mut self, repo: Repo, train: Train) -> Result<(), Self::Error> {
        for &cid in train.candidates() {
            let seq = self.next_candidate_seq;
            self.next_candidate_seq += 1;
            if self.candidate_seqs.insert(cid, seq).is_some() {
                return Err(self.bad(format!("candidate {cid} appears twice across trains")));
            }
        }
        write_train(self.tx, &repo, &train)
    }

    fn on_candidate(&mut self, candidate: Candidate) -> Result<(), Self::Error> {
        let Some(seq) = self.candidate_seqs.remove(&candidate.id) else {
            return Err(self.bad(format!("candidate {} isn't in any train", candidate.id)));
        };
        write_candidate(self.tx, seq, &candidate)
    }
}
