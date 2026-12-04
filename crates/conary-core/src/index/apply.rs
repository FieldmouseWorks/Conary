//! Streaming full rebuild and incremental tail catch-up for `ledger-index.db`.
//!
//! Both cold builds and incremental tail catch-ups share [`ScratchLedger`],
//! which loads only the rows touched by each op, delegates validation and state
//! transitions directly to [`Ledger::check`] and [`Ledger::apply`] (zero logic
//! divergence), and flushes mutated rows atomically inside one SQLite
//! transaction.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ed25519_dalek::VerifyingKey;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::id::{CandidateId, ChangeId, OpId};
use crate::ledger::{Invalid, Ledger};
use crate::log::stream::{self, prefix_hasher};
use crate::log::{self, Anchor, LogError, Mark, Tail};
use crate::op::{Body, Op, Repo};

use super::IndexError;
use super::query::{change_id_by_pr, change_id_by_trunk, load_change_with_order, load_train};
use super::schema::{
    Meta, Stamp, StoredLanding, clear_tables, status_str, verifying_key_hex, write_meta,
};

/// Flush and evict the scratch cache during rebuilds and incremental catch-up
/// once cached changes, candidates, or outside records reach this cap so peak
/// RAM stays bounded regardless of whether history is change-heavy or
/// candidate-heavy.
const EVICT_THRESHOLD: usize = 2048;

fn evict_threshold() -> usize {
    #[cfg(test)]
    {
        test_hooks::threshold()
    }
    #[cfg(not(test))]
    {
        EVICT_THRESHOLD
    }
}

struct ChangeSlot {
    seq_order: i64,
    persisted_revisions: usize,
    persisted_evidence: usize,
    persisted_classes: usize,
    degradations_dirty: bool,
    intent_dirty: bool,
}

struct ScratchLedger {
    ledger: Ledger,
    changes: HashMap<ChangeId, ChangeSlot>,
    dirty_changes: HashSet<ChangeId>,
    loaded_trains: HashSet<Repo>,
    dirty_trains: HashSet<Repo>,
    loaded_candidates: HashSet<CandidateId>,
    candidate_seqs: HashMap<CandidateId, i64>,
    dirty_candidates: HashSet<CandidateId>,
    next_change_order: i64,
    next_candidate_seq: i64,
    next_outside_ord: i64,
}

impl ScratchLedger {
    fn open(conn: &Connection) -> Result<Self, IndexError> {
        let next_change_order: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq_order), 0) + 1 FROM changes",
            [],
            |r| r.get(0),
        )?;
        let next_candidate_seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM candidates",
            [],
            |r| r.get(0),
        )?;
        let next_outside_ord: i64 =
            conn.query_row("SELECT COALESCE(MAX(ord), 0) + 1 FROM outside", [], |r| {
                r.get(0)
            })?;
        Ok(Self {
            ledger: Ledger::default(),
            changes: HashMap::new(),
            dirty_changes: HashSet::new(),
            loaded_trains: HashSet::new(),
            dirty_trains: HashSet::new(),
            loaded_candidates: HashSet::new(),
            candidate_seqs: HashMap::new(),
            dirty_candidates: HashSet::new(),
            next_change_order,
            next_candidate_seq,
            next_outside_ord,
        })
    }

    fn clear_cache(&mut self) {
        self.ledger.clear_for_index();
        self.changes.clear();
        self.dirty_changes.clear();
        self.loaded_trains.clear();
        self.dirty_trains.clear();
        self.loaded_candidates.clear();
        self.candidate_seqs.clear();
        self.dirty_candidates.clear();
    }

    /// Flushes and evicts cached scratch state inside the open transaction
    /// whenever cached changes, candidates, or outside entries reach the cap.
    fn maybe_evict(&mut self, conn: &Connection) -> Result<(), IndexError> {
        let limit = evict_threshold();
        let candidates = self.ledger.candidate_count();
        #[cfg(test)]
        test_hooks::observe_candidates(candidates);
        if self.ledger.change_count() >= limit
            || candidates >= limit
            || self.ledger.outside_count() >= limit
        {
            self.flush_dirty(conn)?;
            self.clear_cache();
            #[cfg(test)]
            test_hooks::record_eviction();
        }
        Ok(())
    }

    fn ensure_change(&mut self, conn: &Connection, id: ChangeId) -> Result<(), IndexError> {
        if self.changes.contains_key(&id) {
            return Ok(());
        }
        if let Some((seq_order, c)) = load_change_with_order(conn, id)? {
            let slot = ChangeSlot {
                seq_order,
                persisted_revisions: c.revisions.len(),
                persisted_evidence: c.evidence.len(),
                persisted_classes: c.classes.len(),
                degradations_dirty: false,
                intent_dirty: false,
            };
            self.changes.insert(id, slot);
            self.ledger.insert_change_for_index(c);
        }
        Ok(())
    }

    fn ensure_train(&mut self, conn: &Connection, repo: &Repo) -> Result<(), IndexError> {
        if !self.loaded_trains.insert(repo.clone()) {
            return Ok(());
        }
        if let Some(train) = load_train(conn, repo)? {
            self.ledger.insert_train_for_index(repo.clone(), train);
        }
        Ok(())
    }

    fn ensure_candidate(&mut self, conn: &Connection, id: CandidateId) -> Result<(), IndexError> {
        if !self.loaded_candidates.insert(id) {
            return Ok(());
        }
        let row: Option<(i64, String)> = conn
            .query_row(
                "SELECT seq, data_json FROM candidates WHERE id = ?1",
                [id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((seq, json)) = row {
            let candidate: crate::ledger::Candidate = serde_json::from_str(&json).map_err(|e| {
                IndexError::CorruptIndex(format!("invalid candidate in index: {e}"))
            })?;
            self.candidate_seqs.insert(id, seq);
            self.ledger.insert_candidate_for_index(candidate);
        }
        Ok(())
    }

    /// Loads the transitive undo graph reachable from `seeds` (following both
    /// `undo.reverts` and `undone_by`), returning every change id loaded in
    /// that component.
    fn ensure_undo_closure(
        &mut self,
        conn: &Connection,
        seeds: &[ChangeId],
    ) -> Result<Vec<ChangeId>, IndexError> {
        let mut seen = HashSet::new();
        let mut queue: VecDeque<ChangeId> = seeds.iter().copied().collect();
        let mut visited = Vec::new();
        while let Some(id) = queue.pop_front() {
            if !seen.insert(id) {
                continue;
            }
            self.ensure_change(conn, id)?;
            visited.push(id);
            if let Some(c) = self.ledger.change(id) {
                if let Some(undo) = &c.undo {
                    queue.extend(undo.reverts.iter().copied());
                }
                queue.extend(c.undone_by.iter().copied());
            }
        }
        Ok(visited)
    }

    /// Loads only the rows required to validate and apply `op`, validates via
    /// [`Ledger::check`], applies via [`Ledger::apply`], and marks touched
    /// entities dirty.
    fn apply_op(&mut self, conn: &Connection, op: &Op) -> Result<Result<(), Invalid>, IndexError> {
        // Track pre-apply train candidates & undo closure so post-apply dirty
        // tracking captures every mutated row.
        let mut pre_candidates: Vec<CandidateId> = Vec::new();
        let mut undo_closure: Vec<ChangeId> = Vec::new();

        match &op.op.body {
            Body::Observe {
                change, repo, pr, ..
            } => {
                self.ensure_change(conn, *change)?;
                if let Some(existing) = change_id_by_pr(conn, repo, *pr)? {
                    self.ensure_change(conn, existing)?;
                }
            }
            Body::Intent { change, .. }
            | Body::Evidence { change, .. }
            | Body::Classify { change, .. }
            | Body::LandedAt { change, .. }
            | Body::Degraded { change, .. }
            | Body::Restored { change, .. } => {
                self.ensure_change(conn, *change)?;
            }
            Body::Revision { change, .. } | Body::Close { change } | Body::Leave { change, .. } => {
                self.ensure_change(conn, *change)?;
                if let Some(repo) = self.ledger.change(*change).map(|c| c.repo.clone()) {
                    self.ensure_train(conn, &repo)?;
                    if let Some(cid) = self.ledger.train(&repo).and_then(|t| t.in_flight()) {
                        self.ensure_candidate(conn, cid)?;
                        pre_candidates.push(cid);
                    }
                }
            }
            Body::Land { change, after, .. } => {
                self.ensure_change(conn, *change)?;
                if let Some((repo, is_undo)) = self
                    .ledger
                    .change(*change)
                    .map(|c| (c.repo.clone(), c.undo.is_some()))
                {
                    if let Some(taken) = change_id_by_trunk(conn, &repo, after)? {
                        self.ledger
                            .insert_trunk_for_index(repo.clone(), after.clone(), taken);
                    }
                    self.ensure_train(conn, &repo)?;
                    if let Some(t) = self.ledger.train(&repo) {
                        if let Some(cid) = t.in_flight() {
                            pre_candidates.push(cid);
                        }
                        if let Some(last) = t.candidates().last().copied()
                            && !pre_candidates.contains(&last)
                        {
                            pre_candidates.push(last);
                        }
                    }
                    for &cid in &pre_candidates {
                        self.ensure_candidate(conn, cid)?;
                    }
                    if is_undo {
                        undo_closure = self.ensure_undo_closure(conn, &[*change])?;
                    }
                }
            }
            Body::Reopen { change } => {
                self.ensure_change(conn, *change)?;
                if self
                    .ledger
                    .change(*change)
                    .is_some_and(|c| c.undo.is_some())
                {
                    undo_closure = self.ensure_undo_closure(conn, &[*change])?;
                }
            }
            Body::Outside { repo, .. } => {
                self.ensure_train(conn, repo)?;
            }
            Body::Join { change, .. } => {
                self.ensure_change(conn, *change)?;
                if let Some(repo) = self.ledger.change(*change).map(|c| c.repo.clone()) {
                    self.ensure_train(conn, &repo)?;
                }
            }
            Body::Candidate {
                candidate, repo, ..
            } => {
                self.ensure_candidate(conn, *candidate)?;
                self.ensure_train(conn, repo)?;
            }
            Body::CandidateEvidence { candidate, .. } | Body::Finish { candidate, .. } => {
                self.ensure_candidate(conn, *candidate)?;
            }
            Body::Verdict { candidate, .. } => {
                self.ensure_candidate(conn, *candidate)?;
                if let Some(repo) = self.ledger.candidate(*candidate).map(|c| c.repo.clone()) {
                    self.ensure_train(conn, &repo)?;
                }
            }
            Body::Release { candidate } => {
                self.ensure_candidate(conn, *candidate)?;
                if let Some(repo) = self.ledger.candidate(*candidate).map(|c| c.repo.clone()) {
                    self.ensure_train(conn, &repo)?;
                    let (held_ids, cand_ids): (Vec<ChangeId>, Vec<CandidateId>) = self
                        .ledger
                        .train(&repo)
                        .map(|t| (t.held_changes().collect(), t.candidates().to_vec()))
                        .unwrap_or_default();
                    let mut needed: Vec<crate::op::Member> = Vec::new();
                    for cid in held_ids {
                        self.ensure_change(conn, cid)?;
                        if let Some(c) = self.ledger.change(cid)
                            && c.status() == crate::ledger::Status::Open
                            && let Some(rev) = c.current
                            && self.ledger.train(&repo).and_then(|t| t.held(cid, rev))
                                == Some(crate::ledger::Held::Red)
                        {
                            needed.push(crate::op::Member {
                                change: cid,
                                revision: rev,
                            });
                        }
                    }
                    // Load only the suffix of train candidates that
                    // `Ledger::red_alone` scans (newest first until each
                    // active red-held change finds its matching red candidate).
                    if !needed.is_empty() {
                        for cand_id in cand_ids.into_iter().rev() {
                            self.ensure_candidate(conn, cand_id)?;
                            if let Some(cand) = self.ledger.candidate(cand_id)
                                && cand.state == crate::ledger::State::Red
                                && cand.changes.len() == 1
                            {
                                needed.retain(|m| m != &cand.changes[0]);
                                if needed.is_empty() {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            Body::Undo {
                change, reverts, ..
            } => {
                let mut seeds = Vec::with_capacity(1 + reverts.len());
                seeds.push(*change);
                seeds.extend_from_slice(reverts);
                undo_closure = self.ensure_undo_closure(conn, &seeds)?;
            }
        }

        if let Err(invalid) = self.ledger.check(&op.op.body) {
            return Ok(Err(invalid));
        }
        self.ledger.apply(op);

        // Mark dirty rows according to what `apply` touched.
        match &op.op.body {
            Body::Observe { change, .. } => {
                let seq_order = self.next_change_order;
                self.next_change_order += 1;
                self.changes.insert(
                    *change,
                    ChangeSlot {
                        seq_order,
                        persisted_revisions: 0,
                        persisted_evidence: 0,
                        persisted_classes: 0,
                        degradations_dirty: false,
                        intent_dirty: false,
                    },
                );
                self.dirty_changes.insert(*change);
            }
            Body::Intent { change, .. } => {
                self.dirty_changes.insert(*change);
                if let Some(slot) = self.changes.get_mut(change) {
                    slot.intent_dirty = true;
                }
            }
            Body::Evidence { change, .. }
            | Body::Classify { change, .. }
            | Body::LandedAt { change, .. }
            | Body::Reopen { change } => {
                self.dirty_changes.insert(*change);
            }
            Body::Degraded { change, .. } | Body::Restored { change, .. } => {
                self.dirty_changes.insert(*change);
                if let Some(slot) = self.changes.get_mut(change) {
                    slot.degradations_dirty = true;
                }
            }
            Body::Revision { change, .. } | Body::Close { change } | Body::Leave { change, .. } => {
                self.dirty_changes.insert(*change);
                if let Some(repo) = self.ledger.change(*change).map(|c| c.repo.clone())
                    && self.ledger.train(&repo).is_some()
                {
                    self.dirty_trains.insert(repo);
                }
                self.dirty_candidates.extend(pre_candidates);
            }
            Body::Land { change, .. } => {
                self.dirty_changes.insert(*change);
                if let Some(repo) = self.ledger.change(*change).map(|c| c.repo.clone())
                    && self.ledger.train(&repo).is_some()
                {
                    self.dirty_trains.insert(repo);
                }
                self.dirty_candidates.extend(pre_candidates);
                for id in undo_closure {
                    if self.changes.contains_key(&id) {
                        self.dirty_changes.insert(id);
                    }
                }
            }
            Body::Outside { repo, .. } => {
                if self.ledger.train(repo).is_some() {
                    self.dirty_trains.insert(repo.clone());
                }
            }
            Body::Join { change, .. } => {
                self.dirty_changes.insert(*change);
                if let Some(repo) = self.ledger.change(*change).map(|c| c.repo.clone()) {
                    self.dirty_trains.insert(repo);
                }
            }
            Body::Candidate {
                candidate, repo, ..
            } => {
                let seq = self.next_candidate_seq;
                self.next_candidate_seq += 1;
                self.loaded_candidates.insert(*candidate);
                self.candidate_seqs.insert(*candidate, seq);
                self.dirty_candidates.insert(*candidate);
                self.dirty_trains.insert(repo.clone());
            }
            Body::CandidateEvidence { candidate, .. } | Body::Finish { candidate, .. } => {
                self.dirty_candidates.insert(*candidate);
            }
            Body::Verdict { candidate, .. } => {
                self.dirty_candidates.insert(*candidate);
                if let Some(repo) = self.ledger.candidate(*candidate).map(|c| c.repo.clone()) {
                    self.dirty_trains.insert(repo);
                }
            }
            Body::Release { candidate } => {
                if let Some(repo) = self.ledger.candidate(*candidate).map(|c| c.repo.clone()) {
                    self.dirty_trains.insert(repo);
                }
            }
            Body::Undo { .. } => {
                for id in undo_closure {
                    if self.changes.contains_key(&id) {
                        self.dirty_changes.insert(id);
                    }
                }
            }
        }
        Ok(Ok(()))
    }

    fn flush_dirty(&mut self, conn: &Connection) -> Result<(), IndexError> {
        let mut upsert_change = conn.prepare_cached(
            "INSERT INTO changes (
                id, seq_order, repo, pr, author_json, author_session, seen,
                status, closed, current_rev, last_op_id,
                intent_summary, intent_body, intent_task,
                landing_json, landing_after, undo_json, reverted_by, undone_by_json
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                ?15, ?16, ?17, ?18, ?19
            ) ON CONFLICT(id) DO UPDATE SET
                status = excluded.status,
                closed = excluded.closed,
                current_rev = excluded.current_rev,
                last_op_id = excluded.last_op_id,
                intent_summary = excluded.intent_summary,
                intent_body = excluded.intent_body,
                intent_task = excluded.intent_task,
                landing_json = excluded.landing_json,
                landing_after = excluded.landing_after,
                undo_json = excluded.undo_json,
                reverted_by = excluded.reverted_by,
                undone_by_json = excluded.undone_by_json",
        )?;
        let mut insert_rev = conn.prepare_cached(
            "INSERT INTO revisions (change_id, ord, id, base, head, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        let mut insert_ev = conn.prepare_cached(
            "INSERT INTO evidence (change_id, ord, revision, kind, check_name, result, source, attest_json, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        let mut insert_class = conn.prepare_cached(
            "INSERT INTO classes (change_id, ord, revision, class, because, docs, policy, raised_json, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        let mut del_deg = conn.prepare_cached("DELETE FROM degradations WHERE change_id = ?1")?;
        let mut insert_deg = conn.prepare_cached(
            "INSERT INTO degradations (change_id, ord, revision, what_json, why, at, restored)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        let mut del_fts = conn.prepare_cached("DELETE FROM intent_fts WHERE rowid = ?1")?;
        let mut insert_fts = conn.prepare_cached(
            "INSERT INTO intent_fts (rowid, change_id, summary, body, task)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;

        let dirty_ids: Vec<ChangeId> = self.dirty_changes.drain().collect();
        for id in dirty_ids {
            let Some(c) = self.ledger.change(id) else {
                continue;
            };
            let slot = self.changes.get_mut(&id).expect("dirty change has a slot");
            let id_str = id.to_string();
            let author_json = serde_json::to_string(&c.author).expect("actor serializes");
            let landing_json = c.landing.as_ref().map(|l| {
                serde_json::to_string(&StoredLanding::from(l)).expect("landing serializes")
            });
            let landing_after = c.landing.as_ref().map(|l| l.after.as_str().to_owned());
            let undo_json = c
                .undo
                .as_ref()
                .map(|u| serde_json::to_string(u).expect("undo serializes"));
            let undone_by_json = serde_json::to_string(&c.undone_by).expect("undone_by serializes");
            let intent_summary = c.intent.as_ref().map(|i| i.summary.as_str());
            let intent_body = c.intent.as_ref().map(|i| i.body.as_str());
            let intent_task = c.intent.as_ref().and_then(|i| i.task.as_deref());

            upsert_change.execute(params![
                id_str,
                slot.seq_order,
                c.repo.to_string(),
                c.pr as i64,
                author_json,
                c.author.session.as_deref(),
                c.seen,
                status_str(c.status()),
                i64::from(c.is_closed()),
                c.current.map(|r| r.to_string()),
                c.last().map(|o| o.to_string()),
                intent_summary,
                intent_body,
                intent_task,
                landing_json,
                landing_after,
                undo_json,
                c.reverted_by.map(|r| r.to_string()),
                undone_by_json,
            ])?;

            for (ord, r) in c
                .revisions
                .iter()
                .enumerate()
                .skip(slot.persisted_revisions)
            {
                insert_rev.execute(params![
                    id_str,
                    ord as i64,
                    r.id.to_string(),
                    r.base.as_str(),
                    r.head.as_str(),
                    r.at,
                ])?;
            }
            slot.persisted_revisions = c.revisions.len();

            for (ord, e) in c.evidence.iter().enumerate().skip(slot.persisted_evidence) {
                let kind = serde_json::to_value(e.kind)
                    .expect("kind serializes")
                    .as_str()
                    .expect("kind string")
                    .to_owned();
                let result = serde_json::to_value(e.result)
                    .expect("outcome serializes")
                    .as_str()
                    .expect("outcome string")
                    .to_owned();
                let attest_json = e
                    .attest
                    .as_ref()
                    .map(|a| serde_json::to_string(a).expect("attest serializes"));
                insert_ev.execute(params![
                    id_str,
                    ord as i64,
                    e.revision.to_string(),
                    kind,
                    e.check,
                    result,
                    e.source,
                    attest_json,
                    e.at,
                ])?;
            }
            slot.persisted_evidence = c.evidence.len();

            for (ord, k) in c.classes.iter().enumerate().skip(slot.persisted_classes) {
                let class = serde_json::to_value(k.class)
                    .expect("class serializes")
                    .as_str()
                    .expect("class string")
                    .to_owned();
                let raised_json = serde_json::to_string(&k.raised).expect("raised serializes");
                insert_class.execute(params![
                    id_str,
                    ord as i64,
                    k.revision.to_string(),
                    class,
                    k.because.as_deref(),
                    i64::from(k.docs),
                    k.policy,
                    raised_json,
                    k.at,
                ])?;
            }
            slot.persisted_classes = c.classes.len();

            if slot.degradations_dirty {
                del_deg.execute([&id_str])?;
                for (ord, d) in c.degradations.iter().enumerate() {
                    let what_json = serde_json::to_string(&d.what).expect("degraded serializes");
                    insert_deg.execute(params![
                        id_str,
                        ord as i64,
                        d.revision.to_string(),
                        what_json,
                        d.why,
                        d.at,
                        d.restored,
                    ])?;
                }
                slot.degradations_dirty = false;
            }

            if slot.intent_dirty {
                del_fts.execute([slot.seq_order])?;
                if let Some(intent) = &c.intent {
                    insert_fts.execute(params![
                        slot.seq_order,
                        id_str,
                        intent.summary,
                        intent.body,
                        intent.task.as_deref().unwrap_or(""),
                    ])?;
                }
                slot.intent_dirty = false;
            }
        }

        let mut upsert_train = conn.prepare_cached(
            "INSERT INTO trains (repo, data_json) VALUES (?1, ?2)
             ON CONFLICT(repo) DO UPDATE SET data_json = excluded.data_json",
        )?;
        for repo in self.dirty_trains.drain() {
            if let Some(train) = self.ledger.train(&repo) {
                let data_json = serde_json::to_string(train).expect("train serializes");
                upsert_train.execute(params![repo.to_string(), data_json])?;
            }
        }

        let mut upsert_cand = conn.prepare_cached(
            "INSERT INTO candidates (id, repo, seq, tree, commit_id, data_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET data_json = excluded.data_json",
        )?;
        for cid in self.dirty_candidates.drain() {
            if let Some(cand) = self.ledger.candidate(cid) {
                let seq = self.candidate_seqs[&cid];
                let data_json = serde_json::to_string(cand).expect("candidate serializes");
                upsert_cand.execute(params![
                    cid.to_string(),
                    cand.repo.to_string(),
                    seq,
                    cand.tree.as_str(),
                    cand.commit.as_str(),
                    data_json,
                ])?;
            }
        }

        let outside = self.ledger.take_outside_for_index();
        if !outside.is_empty() {
            let mut insert_outside = conn.prepare_cached(
                "INSERT INTO outside (ord, repo, before_commit, after_commit, at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for o in outside {
                let ord = self.next_outside_ord;
                self.next_outside_ord += 1;
                insert_outside.execute(params![
                    ord,
                    o.repo.to_string(),
                    o.before.as_ref().map(|c| c.as_str()),
                    o.after.as_str(),
                    o.at,
                ])?;
            }
        }
        Ok(())
    }
}

/// Checks `anchor` against the `ops` table in O(log N).
pub(crate) fn check_anchor_in_db(
    conn: &Connection,
    anchor: Option<Anchor>,
) -> Result<(), IndexError> {
    let Some(a) = anchor else {
        return Ok(());
    };
    let found: Option<String> = conn
        .query_row(
            "SELECT op_id FROM ops WHERE seq = ?1",
            [a.seq as i64],
            |r| r.get(0),
        )
        .optional()?;
    let found_id = found.and_then(|s| s.parse::<OpId>().ok());
    a.found(found_id).map_err(IndexError::Log)
}

/// Rebuilds the entire index from `ops.jsonl` inside a single `IMMEDIATE`
/// transaction, streaming via `BufReader` and honoring `Mark`.
pub(crate) fn rebuild_full(
    conn: &mut Connection,
    ledger_dir: &Path,
    key: &VerifyingKey,
    now_stamp: Stamp,
) -> Result<(), IndexError> {
    // Load anchor and mark before opening ops.jsonl (matches reader::whole).
    let anchor = log::load_anchor(ledger_dir)?;
    let mark = Mark::load(ledger_dir);
    let key_hex = verifying_key_hex(key);

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    clear_tables(&tx)?;

    let log_path = log::log_path(ledger_dir);
    let (log_len, log_whole, prefix_blake3, head_seq, head_op_id, invalid) =
        match File::open(&log_path) {
            Ok(mut file) => {
                let (streamed, hasher, (mut scratch, invalid)) = stream::stream_whole(
                    &mut file,
                    key,
                    mark.as_ref(),
                    true,
                    || {
                        clear_tables(&tx)?;
                        Ok::<_, IndexError>((ScratchLedger::open(&tx)?, None::<(OpId, Invalid)>))
                    },
                    |(scratch, invalid), seq, op| {
                        insert_op(&tx, seq, &op)?;
                        if invalid.is_none() {
                            if let Err(e) = scratch.apply_op(&tx, &op)? {
                                *invalid = Some((op.id, e));
                            } else {
                                scratch.maybe_evict(&tx)?;
                            }
                        }
                        Ok(())
                    },
                )?;
                scratch.flush_dirty(&tx)?;
                (
                    streamed.whole_len,
                    streamed.tail != Tail::Unterminated,
                    *hasher.finalize().as_bytes(),
                    streamed.count as u64,
                    streamed.last,
                    invalid,
                )
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                (0, true, *blake3::hash(b"").as_bytes(), 0, None, None)
            }
            Err(e) => return Err(LogError::from(e).into()),
        };

    check_anchor_in_db(&tx, anchor)?;
    if let Some((id, e)) = invalid {
        return Err(IndexError::Invalid(format!(
            "op {id} in the log doesn't apply: {e}"
        )));
    }

    let meta = Meta {
        verifying_key: key_hex,
        stamp: now_stamp,
        log_len,
        log_whole,
        prefix_blake3,
        head_seq,
        head_op_id,
        anchor_seq: anchor.map(|a| a.seq as u64),
        anchor_op_id: anchor.map(|a| a.op),
        complete: true,
    };
    write_meta(&tx, &meta)?;
    tx.commit()?;
    Ok(())
}

pub(crate) enum Incremental {
    Applied,
    NeedsRebuild,
}

/// Attempts an incremental tail catch-up from `meta.log_len` to EOF.
/// Returns `Ok(Incremental::NeedsRebuild)` whenever the file was replaced,
/// shrunk, edited in prefix, ended on an unterminated op, or failed any check
/// that a full rebuild must decide.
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
    let anchor = log::load_anchor(ledger_dir)?;
    let log_path = log::log_path(ledger_dir);
    let mut file = match File::open(&log_path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if meta.stamp.log.is_some() || meta.log_len > 0 {
                return Ok(Incremental::NeedsRebuild);
            }
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            check_anchor_in_db(&tx, anchor)?;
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
    if check_anchor_in_db(&tx, anchor).is_err() || invalid.is_some() {
        return Ok(Incremental::NeedsRebuild);
    }

    let new_meta = Meta {
        verifying_key: meta.verifying_key.clone(),
        stamp: now_stamp,
        log_len: meta.log_len + streamed.whole_len,
        log_whole: true,
        prefix_blake3: *hasher.finalize().as_bytes(),
        head_seq: meta.head_seq + streamed.count as u64,
        head_op_id: streamed.last,
        anchor_seq: anchor.map(|a| a.seq as u64),
        anchor_op_id: anchor.map(|a| a.op),
        complete: true,
    };
    write_meta(&tx, &new_meta)?;
    tx.commit()?;
    Ok(Incremental::Applied)
}

fn insert_op(tx: &Transaction<'_>, seq: usize, op: &Op) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached("INSERT INTO ops (seq, op_id, at) VALUES (?1, ?2, ?3)")?;
    stmt.execute(params![seq as i64, op.id.to_string(), op.op.at])?;
    Ok(())
}

#[cfg(test)]
pub(super) use test_hooks::{evictions, peak_candidates, with_threshold};

#[cfg(test)]
mod test_hooks {
    use std::cell::Cell;

    thread_local! {
        static THRESHOLD: Cell<usize> = const { Cell::new(super::EVICT_THRESHOLD) };
        static EVICTIONS: Cell<usize> = const { Cell::new(0) };
        static PEAK_CANDIDATES: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn threshold() -> usize {
        THRESHOLD.get()
    }

    pub(crate) fn record_eviction() {
        EVICTIONS.set(EVICTIONS.get() + 1);
    }

    pub(crate) fn observe_candidates(count: usize) {
        if count > PEAK_CANDIDATES.get() {
            PEAK_CANDIDATES.set(count);
        }
    }

    pub(in crate::index) fn evictions() -> usize {
        EVICTIONS.get()
    }

    pub(in crate::index) fn peak_candidates() -> usize {
        PEAK_CANDIDATES.get()
    }

    pub(in crate::index) fn with_threshold<T>(limit: usize, f: impl FnOnce() -> T) -> T {
        struct Reset(usize);
        impl Drop for Reset {
            fn drop(&mut self) {
                THRESHOLD.set(self.0);
            }
        }
        let prev = THRESHOLD.replace(limit);
        let _guard = Reset(prev);
        EVICTIONS.set(0);
        PEAK_CANDIDATES.set(0);
        f()
    }
}
