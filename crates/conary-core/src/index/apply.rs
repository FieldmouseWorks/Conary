//! Applying ops to `ledger-index.db`, for the full rebuild and incremental
//! tail catch-up ([`super::catch_up`]).
//!
//! Both cold builds and incremental tail catch-ups share [`ScratchLedger`],
//! which loads only the rows touched by each op, delegates validation and state
//! transitions directly to [`Ledger::check`] and [`Ledger::apply`] (zero logic
//! divergence), and flushes mutated rows atomically inside one SQLite
//! transaction.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use ed25519_dalek::VerifyingKey;
use rusqlite::{Connection, OptionalExtension, params};

use crate::id::{CandidateId, ChangeId, OpId};
use crate::ledger::{Candidate, Change, Invalid, Ledger, Outside, Train};
use crate::log::{Anchor, Manifest, active};
use crate::op::{Body, Op, Repo};

use super::IndexError;
use super::changes;
use super::query::{change_id_by_pr, change_id_by_trunk, latest_red_alone_candidate, load_train};
use super::schema::StoredLanding;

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

pub(super) struct ScratchLedger {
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
    pub(super) fn open(conn: &Connection) -> Result<Self, IndexError> {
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
    pub(super) fn maybe_evict(&mut self, conn: &Connection) -> Result<(), IndexError> {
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
        if let Some((seq_order, c)) = changes::load_one(conn, id)? {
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
    pub(super) fn apply_op(
        &mut self,
        conn: &Connection,
        op: &Op,
    ) -> Result<Result<(), Invalid>, IndexError> {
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
                if let Some((repo, sole_change)) = self.ledger.candidate(*candidate).map(|c| {
                    (
                        c.repo.clone(),
                        (c.changes.len() == 1).then(|| c.changes[0].change),
                    )
                }) {
                    self.ensure_train(conn, &repo)?;
                    if let Some(cid) = sole_change {
                        self.ensure_change(conn, cid)?;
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

        let checked = match &op.op.body {
            Body::Release { candidate } => {
                self.ledger.check_release_with(*candidate, |repo, member| {
                    latest_red_alone_candidate(conn, repo, member.change, member.revision)
                })?
            }
            body => self.ledger.check(body),
        };
        if let Err(invalid) = checked {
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

    pub(super) fn flush_dirty(&mut self, conn: &Connection) -> Result<(), IndexError> {
        let dirty_ids: Vec<ChangeId> = self.dirty_changes.drain().collect();
        for id in dirty_ids {
            let Some(c) = self.ledger.change(id) else {
                continue;
            };
            let slot = self.changes.get_mut(&id).expect("dirty change has a slot");
            write_change(
                conn,
                slot.seq_order,
                c,
                (
                    slot.persisted_revisions,
                    slot.persisted_evidence,
                    slot.persisted_classes,
                ),
                slot.degradations_dirty,
                slot.intent_dirty,
                true,
            )?;
            slot.persisted_revisions = c.revisions.len();
            slot.persisted_evidence = c.evidence.len();
            slot.persisted_classes = c.classes.len();
            slot.degradations_dirty = false;
            slot.intent_dirty = false;
        }

        for repo in self.dirty_trains.drain() {
            if let Some(train) = self.ledger.train(&repo) {
                write_train(conn, &repo, train)?;
            }
        }

        for cid in self.dirty_candidates.drain() {
            if let Some(cand) = self.ledger.candidate(cid) {
                let seq = self.candidate_seqs[&cid];
                write_candidate(conn, seq, cand)?;
            }
        }

        for o in self.ledger.take_outside_for_index() {
            let ord = self.next_outside_ord;
            self.next_outside_ord += 1;
            write_outside(conn, ord, &o)?;
        }
        Ok(())
    }
}

/// Inserts or updates a change row and its child tables (`revisions`,
/// `evidence`, `classes`, `degradations`, `intent_fts`). When `replace` is
/// `false` (cold seed into freshly cleared tables), existing degradation and
/// FTS rows don't need to be deleted before inserting.
pub(super) fn write_change(
    conn: &Connection,
    seq_order: i64,
    c: &Change,
    from: (usize, usize, usize),
    degradations_dirty: bool,
    intent_dirty: bool,
    replace: bool,
) -> Result<(), IndexError> {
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
    let id_str = c.id.to_string();
    let author_json = serde_json::to_string(&c.author).expect("actor serializes");
    let landing_json = c
        .landing
        .as_ref()
        .map(|l| serde_json::to_string(&StoredLanding::from(l)).expect("landing serializes"));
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
        seq_order,
        c.repo.to_string(),
        c.pr as i64,
        author_json,
        c.author.session.as_deref(),
        c.seen,
        c.status().as_str(),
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

    let (persisted_revisions, persisted_evidence, persisted_classes) = from;
    if persisted_revisions < c.revisions.len() {
        let mut insert_rev = conn.prepare_cached(
            "INSERT INTO revisions (change_id, ord, id, base, head, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for (ord, r) in c.revisions.iter().enumerate().skip(persisted_revisions) {
            insert_rev.execute(params![
                id_str,
                ord as i64,
                r.id.to_string(),
                r.base.as_str(),
                r.head.as_str(),
                r.at,
            ])?;
        }
    }

    if persisted_evidence < c.evidence.len() {
        let mut insert_ev = conn.prepare_cached(
            "INSERT INTO evidence (change_id, ord, revision, kind, check_name, result, source, attest_json, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for (ord, e) in c.evidence.iter().enumerate().skip(persisted_evidence) {
            let attest_json = e
                .attest
                .as_ref()
                .map(|a| serde_json::to_string(a).expect("attest serializes"));
            insert_ev.execute(params![
                id_str,
                ord as i64,
                e.revision.to_string(),
                e.kind.as_str(),
                e.check,
                e.result.as_str(),
                e.source,
                attest_json,
                e.at,
            ])?;
        }
    }

    if persisted_classes < c.classes.len() {
        let mut insert_class = conn.prepare_cached(
            "INSERT INTO classes (change_id, ord, revision, class, because, docs, policy, raised_json, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for (ord, k) in c.classes.iter().enumerate().skip(persisted_classes) {
            let raised_json = serde_json::to_string(&k.raised).expect("raised serializes");
            insert_class.execute(params![
                id_str,
                ord as i64,
                k.revision.to_string(),
                k.class.as_str(),
                k.because.as_deref(),
                i64::from(k.docs),
                k.policy,
                raised_json,
                k.at,
            ])?;
        }
    }

    if degradations_dirty {
        if replace {
            let mut del_deg =
                conn.prepare_cached("DELETE FROM degradations WHERE change_id = ?1")?;
            del_deg.execute([&id_str])?;
        }
        if !c.degradations.is_empty() {
            let mut insert_deg = conn.prepare_cached(
                "INSERT INTO degradations (change_id, ord, revision, what_json, why, at, restored)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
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
        }
    }

    if intent_dirty {
        if replace {
            let mut del_fts = conn.prepare_cached("DELETE FROM intent_fts WHERE rowid = ?1")?;
            del_fts.execute([seq_order])?;
        }
        if let Some(intent) = &c.intent {
            let mut insert_fts = conn.prepare_cached(
                "INSERT INTO intent_fts (rowid, change_id, summary, body, task)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            insert_fts.execute(params![
                seq_order,
                id_str,
                intent.summary,
                intent.body,
                intent.task.as_deref().unwrap_or(""),
            ])?;
        }
    }
    Ok(())
}

pub(super) fn write_train(conn: &Connection, repo: &Repo, train: &Train) -> Result<(), IndexError> {
    let mut upsert_train = conn.prepare_cached(
        "INSERT INTO trains (repo, data_json) VALUES (?1, ?2)
         ON CONFLICT(repo) DO UPDATE SET data_json = excluded.data_json",
    )?;
    let data_json = serde_json::to_string(train).expect("train serializes");
    upsert_train.execute(params![repo.to_string(), data_json])?;
    Ok(())
}

pub(super) fn write_candidate(
    conn: &Connection,
    seq: i64,
    cand: &Candidate,
) -> Result<(), IndexError> {
    let mut upsert_cand = conn.prepare_cached(
        "INSERT INTO candidates (
             id, repo, seq, tree, commit_id, sole_change_id, sole_revision, is_red, data_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO UPDATE SET
             sole_change_id = excluded.sole_change_id,
             sole_revision = excluded.sole_revision,
             is_red = excluded.is_red,
             data_json = excluded.data_json",
    )?;
    let (sole_change_id, sole_revision) = if cand.changes.len() == 1 {
        (
            Some(cand.changes[0].change.to_string()),
            Some(cand.changes[0].revision.to_string()),
        )
    } else {
        (None, None)
    };
    let is_red = i64::from(cand.state == crate::ledger::State::Red);
    let data_json = serde_json::to_string(cand).expect("candidate serializes");
    upsert_cand.execute(params![
        cand.id.to_string(),
        cand.repo.to_string(),
        seq,
        cand.tree.as_str(),
        cand.commit.as_str(),
        sole_change_id,
        sole_revision,
        is_red,
        data_json,
    ])?;
    Ok(())
}

pub(super) fn write_outside(conn: &Connection, ord: i64, o: &Outside) -> Result<(), IndexError> {
    let mut insert_outside = conn.prepare_cached(
        "INSERT INTO outside (ord, repo, before_commit, after_commit, at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    insert_outside.execute(params![
        ord,
        o.repo.to_string(),
        o.before.as_ref().map(|c| c.as_str()),
        o.after.as_str(),
        o.at,
    ])?;
    Ok(())
}

/// Checks `anchor` against the index read up to `base`: one after the base
/// in the `ops` table in O(log N), one at or below it through `manifest`
/// (or loaded from `ledger_dir` when `None`) and the sealed segment holding
/// it, as the log itself checks it.
pub(crate) fn check_anchor_in_db(
    conn: &Connection,
    ledger_dir: &Path,
    key: &VerifyingKey,
    base: Option<Anchor>,
    manifest: Option<&Manifest>,
    anchor: Option<Anchor>,
) -> Result<(), IndexError> {
    let Some(a) = anchor else {
        return Ok(());
    };
    if a.seq <= base.map_or(0, |b| b.seq) {
        return active::check_anchors_with(ledger_dir, key, base, manifest, &[], &[a])
            .map_err(IndexError::Log);
    }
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
