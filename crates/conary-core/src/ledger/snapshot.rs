//! The ledger whole, as a signed checkpoint keeps it (`log::checkpoint`):
//! every field, private ones included, in one fixed order, so a ledger
//! restored from it is the ledger its ops replay to, and the same ledger
//! always writes the same bytes.
//!
//! The types the RPC answers with skip some fields (a change's `closed` and
//! `last`, a landing's `landed_at`) and keep their maps in no order, so the
//! stored form here sits beside them rather than changing them.

use std::fmt;
use std::marker::PhantomData;

use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::id::{CandidateId, ChangeId, CommitId, OpId, RevisionId};
use crate::op::{Actor, Authority, Repo};

use super::{
    Candidate, Change, Classed, Degradation, Evidence, Intent, Landing, Ledger, Outside, Revision,
    Train, Undo,
};

/// [`Landing`], `landed_at` kept.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredLanding {
    pub revision: RevisionId,
    pub before: CommitId,
    pub after: CommitId,
    pub by: Authority,
    pub at: i64,
    pub landed_at: Option<i64>,
    pub candidate: Option<CandidateId>,
}

impl From<&Landing> for StoredLanding {
    fn from(l: &Landing) -> Self {
        Self {
            revision: l.revision,
            before: l.before.clone(),
            after: l.after.clone(),
            by: l.by.clone(),
            at: l.at,
            landed_at: l.landed_at,
            candidate: l.candidate,
        }
    }
}

impl From<StoredLanding> for Landing {
    fn from(s: StoredLanding) -> Self {
        Self {
            revision: s.revision,
            before: s.before,
            after: s.after,
            by: s.by,
            at: s.at,
            landed_at: s.landed_at,
            candidate: s.candidate,
        }
    }
}

/// [`Change`], every field kept.
#[derive(Serialize, Deserialize)]
struct StoredChange {
    id: ChangeId,
    repo: Repo,
    pr: u64,
    author: Actor,
    seen: i64,
    intent: Option<Intent>,
    revisions: Vec<Revision>,
    current: Option<RevisionId>,
    evidence: Vec<Evidence>,
    classes: Vec<Classed>,
    degradations: Vec<Degradation>,
    landing: Option<StoredLanding>,
    undo: Option<Undo>,
    undone_by: Vec<ChangeId>,
    reverted_by: Option<ChangeId>,
    closed: bool,
    last: Option<OpId>,
}

impl From<&Change> for StoredChange {
    fn from(c: &Change) -> Self {
        Self {
            id: c.id,
            repo: c.repo.clone(),
            pr: c.pr,
            author: c.author.clone(),
            seen: c.seen,
            intent: c.intent.clone(),
            revisions: c.revisions.clone(),
            current: c.current,
            evidence: c.evidence.clone(),
            classes: c.classes.clone(),
            degradations: c.degradations.clone(),
            landing: c.landing.as_ref().map(StoredLanding::from),
            undo: c.undo.clone(),
            undone_by: c.undone_by.clone(),
            reverted_by: c.reverted_by,
            closed: c.closed,
            last: c.last,
        }
    }
}

impl From<StoredChange> for Change {
    fn from(s: StoredChange) -> Self {
        Self {
            id: s.id,
            repo: s.repo,
            pr: s.pr,
            author: s.author,
            seen: s.seen,
            intent: s.intent,
            revisions: s.revisions,
            current: s.current,
            evidence: s.evidence,
            classes: s.classes,
            degradations: s.degradations,
            landing: s.landing.map(Landing::from),
            undo: s.undo,
            undone_by: s.undone_by,
            reverted_by: s.reverted_by,
            closed: s.closed,
            last: s.last,
        }
    }
}

/// The ledger's every field. Maps are lists here, sorted by the key's one
/// spelling, so the bytes never depend on a hash map's order; the lookup
/// maps are kept as they are rather than rebuilt, so a restored ledger
/// holds exactly what the one written held.
#[derive(Serialize, Deserialize)]
pub(crate) struct Snapshot {
    head: Option<OpId>,
    seen: Vec<ChangeId>,
    changes: Vec<StoredChange>,
    by_pr: Vec<(Repo, u64, ChangeId)>,
    by_trunk: Vec<(Repo, CommitId, ChangeId)>,
    outside: Vec<Outside>,
    trains: Vec<(Repo, Train)>,
    candidates: Vec<Candidate>,
}

impl Ledger {
    /// Everything this ledger holds, in its one order.
    pub(crate) fn snapshot(&self) -> Snapshot {
        let mut by_pr: Vec<_> = self
            .by_pr
            .iter()
            .map(|((repo, pr), id)| (repo.clone(), *pr, *id))
            .collect();
        by_pr.sort_by(|a, b| a.0.cmp_canonical(&b.0).then(a.1.cmp(&b.1)));
        let mut by_trunk: Vec<_> = self
            .by_trunk
            .iter()
            .map(|((repo, commit), id)| (repo.clone(), commit.clone(), *id))
            .collect();
        by_trunk.sort_by(|a, b| a.0.cmp_canonical(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut trains: Vec<_> = self
            .trains
            .iter()
            .map(|(repo, train)| (repo.clone(), train.clone()))
            .collect();
        trains.sort_by(|a, b| a.0.cmp_canonical(&b.0));
        Snapshot {
            head: self.head,
            seen: self.seen.clone(),
            changes: self.changes.values().map(StoredChange::from).collect(),
            by_pr,
            by_trunk,
            outside: self.outside.clone(),
            trains,
            candidates: self.candidates.values().cloned().collect(),
        }
    }

    /// The ledger `snapshot` was taken of.
    pub(crate) fn from_snapshot(snapshot: Snapshot) -> Self {
        Self {
            changes: snapshot
                .changes
                .into_iter()
                .map(|c| (c.id, Change::from(c)))
                .collect(),
            seen: snapshot.seen,
            by_pr: snapshot
                .by_pr
                .into_iter()
                .map(|(repo, pr, id)| ((repo, pr), id))
                .collect(),
            by_trunk: snapshot
                .by_trunk
                .into_iter()
                .map(|(repo, commit, id)| ((repo, commit), id))
                .collect(),
            outside: snapshot.outside,
            trains: snapshot.trains.into_iter().collect(),
            candidates: snapshot.candidates.into_iter().map(|c| (c.id, c)).collect(),
            head: snapshot.head,
        }
    }

    /// The ledger's state as a checkpoint writes it: its snapshot's JSON.
    pub(crate) fn state_json(&self) -> String {
        serde_json::to_string(&self.snapshot()).expect("a ledger serializes")
    }
}

/// Receives a checkpoint's snapshot one piece at a time while it streams, so
/// a caller writing it straight out never holds the whole ledger in memory.
pub(crate) trait SnapshotSink {
    type Error;

    fn on_head(&mut self, head: Option<OpId>) -> Result<(), Self::Error>;
    fn on_seen(&mut self, seen: Vec<ChangeId>) -> Result<(), Self::Error>;
    fn on_change(&mut self, change: Change) -> Result<(), Self::Error>;
    fn on_outside(&mut self, outside: Outside) -> Result<(), Self::Error>;
    fn on_train(&mut self, repo: Repo, train: Train) -> Result<(), Self::Error>;
    fn on_candidate(&mut self, candidate: Candidate) -> Result<(), Self::Error>;
}

/// [`DeserializeSeed`] that streams a [`Snapshot`]'s JSON object straight
/// into a [`SnapshotSink`], deserializing one [`StoredChange`], [`Outside`],
/// `(Repo, Train)`, or [`Candidate`] at a time and dropping it immediately.
/// `by_pr` and `by_trunk` are skipped with [`IgnoredAny`]. Duplicate or
/// missing snapshot fields are rejected.
pub(crate) struct SnapshotSeed<'a, S: SnapshotSink> {
    pub sink: &'a mut S,
    pub err: &'a mut Option<S::Error>,
}

fn record_sink<E, D: de::Error>(slot: &mut Option<E>, res: Result<(), E>) -> Result<(), D> {
    if let Err(e) = res {
        *slot = Some(e);
        return Err(de::Error::custom("snapshot sink failed"));
    }
    Ok(())
}

struct SeqSeed<'a, T, E, F> {
    err: &'a mut Option<E>,
    on_item: F,
    _marker: PhantomData<T>,
}

impl<'de, T, E, F> DeserializeSeed<'de> for SeqSeed<'_, T, E, F>
where
    T: Deserialize<'de>,
    F: FnMut(T) -> Result<(), E>,
{
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, T, E, F> Visitor<'de> for SeqSeed<'_, T, E, F>
where
    T: Deserialize<'de>,
    F: FnMut(T) -> Result<(), E>,
{
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a sequence")
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<(), A::Error> {
        while let Some(item) = seq.next_element::<T>()? {
            record_sink(self.err, (self.on_item)(item))?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum SnapshotField {
    Head,
    Seen,
    Changes,
    ByPr,
    ByTrunk,
    Outside,
    Trains,
    Candidates,
    #[serde(other)]
    Other,
}

impl<'de, S: SnapshotSink> DeserializeSeed<'de> for SnapshotSeed<'_, S> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        const FIELDS: &[&str] = &[
            "head",
            "seen",
            "changes",
            "by_pr",
            "by_trunk",
            "outside",
            "trains",
            "candidates",
        ];
        deserializer.deserialize_struct("Snapshot", FIELDS, self)
    }
}

impl<'de, S: SnapshotSink> Visitor<'de> for SnapshotSeed<'_, S> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a ledger snapshot object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut head = false;
        let mut seen = false;
        let mut changes = false;
        let mut by_pr = false;
        let mut by_trunk = false;
        let mut outside = false;
        let mut trains = false;
        let mut candidates = false;

        let sink = self.sink;
        let err = self.err;

        while let Some(key) = map.next_key::<SnapshotField>()? {
            match key {
                SnapshotField::Head => {
                    if head {
                        return Err(de::Error::duplicate_field("head"));
                    }
                    head = true;
                    let value: Option<OpId> = map.next_value()?;
                    record_sink(err, sink.on_head(value))?;
                }
                SnapshotField::Seen => {
                    if seen {
                        return Err(de::Error::duplicate_field("seen"));
                    }
                    seen = true;
                    let value: Vec<ChangeId> = map.next_value()?;
                    record_sink(err, sink.on_seen(value))?;
                }
                SnapshotField::Changes => {
                    if changes {
                        return Err(de::Error::duplicate_field("changes"));
                    }
                    changes = true;
                    map.next_value_seed(SeqSeed::<StoredChange, _, _> {
                        err,
                        on_item: |c| sink.on_change(Change::from(c)),
                        _marker: PhantomData,
                    })?;
                }
                SnapshotField::ByPr => {
                    if by_pr {
                        return Err(de::Error::duplicate_field("by_pr"));
                    }
                    by_pr = true;
                    let _: IgnoredAny = map.next_value()?;
                }
                SnapshotField::ByTrunk => {
                    if by_trunk {
                        return Err(de::Error::duplicate_field("by_trunk"));
                    }
                    by_trunk = true;
                    let _: IgnoredAny = map.next_value()?;
                }
                SnapshotField::Outside => {
                    if outside {
                        return Err(de::Error::duplicate_field("outside"));
                    }
                    outside = true;
                    map.next_value_seed(SeqSeed::<Outside, _, _> {
                        err,
                        on_item: |o| sink.on_outside(o),
                        _marker: PhantomData,
                    })?;
                }
                SnapshotField::Trains => {
                    if trains {
                        return Err(de::Error::duplicate_field("trains"));
                    }
                    trains = true;
                    map.next_value_seed(SeqSeed::<(Repo, Train), _, _> {
                        err,
                        on_item: |(repo, train)| sink.on_train(repo, train),
                        _marker: PhantomData,
                    })?;
                }
                SnapshotField::Candidates => {
                    if candidates {
                        return Err(de::Error::duplicate_field("candidates"));
                    }
                    candidates = true;
                    map.next_value_seed(SeqSeed::<Candidate, _, _> {
                        err,
                        on_item: |c| sink.on_candidate(c),
                        _marker: PhantomData,
                    })?;
                }
                SnapshotField::Other => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }

        for (present, name) in [
            (head, "head"),
            (seen, "seen"),
            (changes, "changes"),
            (by_pr, "by_pr"),
            (by_trunk, "by_trunk"),
            (outside, "outside"),
            (trains, "trains"),
            (candidates, "candidates"),
        ] {
            if !present {
                return Err(de::Error::missing_field(name));
            }
        }
        Ok(())
    }
}

/// Proves restoring a ledger loses nothing: for each point in `ops`, the
/// ledger replayed that far, written and read back, refuses and applies
/// every op after it exactly as the ledger replayed afresh does, and ends
/// writing the same bytes as the whole replay.
#[cfg(test)]
pub(crate) fn assert_restores(ops: &[crate::op::Op]) {
    let whole = Ledger::replay(ops).expect("the ops apply").state_json();
    for cut in 0..=ops.len() {
        let mut replayed = Ledger::replay(&ops[..cut]).expect("the ops apply");
        let text = replayed.state_json();
        let mut restored =
            Ledger::from_snapshot(serde_json::from_str(&text).expect("the state reads back"));
        assert_eq!(restored.state_json(), text, "restored at op {cut}");
        // What each later op would be told now, out of its turn included.
        for (i, later) in ops[cut..].iter().enumerate() {
            assert_eq!(
                restored.admit(&later.op.body),
                replayed.admit(&later.op.body),
                "restored at op {cut}, admitting op {}",
                cut + i + 1
            );
        }
        for (i, op) in ops[cut..].iter().enumerate() {
            let at = cut + i + 1;
            assert_eq!(
                restored.admit(&op.op.body),
                replayed.admit(&op.op.body),
                "restored at op {cut}, admitting op {at}"
            );
            assert_eq!(
                restored.check(&op.op.body),
                replayed.check(&op.op.body),
                "restored at op {cut}, checking op {at}"
            );
            restored.apply(op);
            replayed.apply(op);
        }
        assert_eq!(restored.state_json(), whole, "restored at op {cut}");
    }
}
