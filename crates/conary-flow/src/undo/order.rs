//! Real merge-time resolution, net-effect selection, and trunk commit ordering
//! for grouped undos (`undo_since` and `undo_actor`).

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};

use conary_core::ledger::{Change, Invalid, Ledger};
use conary_core::op::{Asked, Body, Repo};
use conary_core::store::StoreError;
use conary_core::{ChangeId, Store};

use crate::api::{ApiCause, ApiError, Source};

use super::UndoError;

/// Each landed change's real landing time in `repo` (ms since the Unix epoch):
/// the merge time recorded on `Land` or `LandedAt`, else GitHub's `merged_at`
/// from `merged_at_by_pr` for historical ledger entries, else the legacy op
/// timestamp bounded above by any later landing in the same trunk chain.
pub(super) fn landing_times(
    ledger: &Ledger,
    repo: &Repo,
    merged_at_by_pr: &HashMap<u64, i64>,
) -> HashMap<ChangeId, i64> {
    let mut times = HashMap::new();
    for chain in ledger.trunk_chains(repo) {
        let mut upper: Option<i64> = None;
        for id in chain.into_iter().rev() {
            let c = ledger.change(id).expect("in the ledger");
            let l = c.landing.as_ref().expect("landed");
            let t = match l.landed_at.or_else(|| merged_at_by_pr.get(&c.pr).copied()) {
                Some(t) => t,
                None => upper.map_or(l.at, |u| l.at.min(u)),
            };
            upper = Some(upper.map_or(t, |u| u.min(t)));
            times.insert(id, t);
        }
    }
    times
}

/// Whether `c` matches what `asked` selects directly, using `times` for
/// time-based cutoffs.
pub(super) fn in_scope(asked: &Asked, times: &HashMap<ChangeId, i64>, c: &Change) -> bool {
    match asked {
        Asked::Actor { session } => c.author.session.as_deref() == Some(session.as_str()),
        Asked::Since { since } => times.get(&c.id).copied().is_some_and(|t| t > *since),
        Asked::Change => false,
    }
}

/// Changes whose undo trees must be refreshed before selection: every landed
/// change currently in scope (reverted or not, so an undo-of-undo landing on
/// GitHub is seen) and every unlanded undo in `repo` that could land into
/// scope (such as an undo of a pre-cutoff change).
pub(super) fn refresh_targets(
    ledger: &Ledger,
    repo: &Repo,
    asked: &Asked,
    times: &HashMap<ChangeId, i64>,
) -> (Vec<ChangeId>, Vec<(ChangeId, u64)>) {
    let mut roots = Vec::new();
    let mut unlanded_undos = Vec::new();
    for c in ledger.changes().filter(|c| &c.repo == repo) {
        if c.landing.is_some() {
            if in_scope(asked, times, c) {
                roots.push(c.id);
            }
        } else if c.undo.is_some() {
            let relevant = match asked {
                Asked::Since { .. } => true,
                Asked::Actor { session } => c.author.session.as_deref() == Some(session.as_str()),
                Asked::Change => false,
            };
            if relevant {
                unlanded_undos.push((c.id, c.pr));
            }
        }
    }
    (roots, unlanded_undos)
}

/// Landed changes in `repo` that have a net effect under `asked` (working out
/// each original change and its undo chain together), ordered newest-first by
/// trunk's real commit order.
pub(super) fn select_newest_first(
    ledger: &Ledger,
    source: &dyn Source,
    repo: &Repo,
    asked: &Asked,
    times: &HashMap<ChangeId, i64>,
) -> Result<Vec<ChangeId>, ApiError> {
    let scope = |c: &Change| in_scope(asked, times, c);
    let mut picked = BTreeSet::new();
    for c in ledger.changes() {
        if &c.repo != repo || c.landing.is_none() || c.reverted_by.is_some() {
            continue;
        }
        // A change whose landed undo was itself undone is not the tip of its
        // undo chain: undoing that later undo is what reverts it again.
        if is_undone_undo(ledger, c.id) {
            continue;
        }
        if ledger.net_in_scope(c.id, &scope) {
            picked.insert(c.id);
        }
    }
    order_newest_first(ledger, source, repo, times, &picked)
}

fn is_undone_undo(ledger: &Ledger, id: ChangeId) -> bool {
    ledger
        .undo_of(id)
        .and_then(|u| ledger.change(u))
        .is_some_and(|u| u.reverted_by.is_some())
}

/// Orders `picked` newest-first by trunk's real commit order: first via the
/// ledger's `before -> after` chains (zero API calls), and across gaps (such as
/// an outside commit between landings) via GitHub's commit ancestry
/// (`merge_base`), falling back to `(landing_time, pr)` only when commits share
/// no ancestry.
fn order_newest_first(
    ledger: &Ledger,
    source: &dyn Source,
    repo: &Repo,
    times: &HashMap<ChangeId, i64>,
    picked: &BTreeSet<ChangeId>,
) -> Result<Vec<ChangeId>, ApiError> {
    if picked.is_empty() {
        return Ok(Vec::new());
    }
    let mut active: Vec<Vec<ChangeId>> = ledger
        .trunk_chains(repo)
        .into_iter()
        .filter(|chain| chain.iter().any(|id| picked.contains(id)))
        .collect();
    if active.len() >= 2 {
        let full = repo.to_string();
        let mut cmp = |a: &Vec<ChangeId>, b: &Vec<ChangeId>| {
            compare_chains(ledger, source, &full, times, a, b)
        };
        merge_sort(&mut active, &mut cmp)?;
    }
    let mut ordered = Vec::with_capacity(picked.len());
    for chain in active.into_iter().rev() {
        for id in chain.into_iter().rev() {
            if picked.contains(&id) {
                ordered.push(id);
            }
        }
    }
    Ok(ordered)
}

/// Compares two disjoint trunk chains oldest-first using their tail commits'
/// ancestry on GitHub.
fn compare_chains(
    ledger: &Ledger,
    source: &dyn Source,
    full: &str,
    times: &HashMap<ChangeId, i64>,
    a: &[ChangeId],
    b: &[ChangeId],
) -> Result<Ordering, ApiError> {
    let tail_a = ledger
        .change(*a.last().expect("non-empty chain"))
        .expect("in ledger");
    let tail_b = ledger
        .change(*b.last().expect("non-empty chain"))
        .expect("in ledger");
    let sha_a = tail_a.landing.as_ref().expect("landed").after.as_str();
    let sha_b = tail_b.landing.as_ref().expect("landed").after.as_str();
    match source.merge_base(full, sha_a, sha_b) {
        Ok(base) if base == sha_a => Ok(Ordering::Less),
        Ok(base) if base == sha_b => Ok(Ordering::Greater),
        Ok(_) => Ok(fallback_order(times, tail_a, tail_b)),
        Err(e) if e.cause() == Some(&ApiCause::HttpStatus(404)) => {
            Ok(fallback_order(times, tail_a, tail_b))
        }
        Err(e) => Err(e),
    }
}

fn fallback_order(times: &HashMap<ChangeId, i64>, a: &Change, b: &Change) -> Ordering {
    let key = |c: &Change| {
        (
            times
                .get(&c.id)
                .copied()
                .or_else(|| c.landing.as_ref().map(|l| l.at)),
            c.pr,
        )
    };
    key(a).cmp(&key(b))
}

/// Stable merge sort with a fallible comparator.
fn merge_sort<T: Clone, E>(
    items: &mut [T],
    cmp: &mut impl FnMut(&T, &T) -> Result<Ordering, E>,
) -> Result<(), E> {
    if items.len() <= 1 {
        return Ok(());
    }
    let mid = items.len() / 2;
    merge_sort(&mut items[..mid], cmp)?;
    merge_sort(&mut items[mid..], cmp)?;
    let (left, right) = (items[..mid].to_vec(), items[mid..].to_vec());
    let (mut i, mut j, mut k) = (0, 0, 0);
    while i < left.len() && j < right.len() {
        if cmp(&left[i], &right[j])? != Ordering::Greater {
            items[k] = left[i].clone();
            i += 1;
        } else {
            items[k] = right[j].clone();
            j += 1;
        }
        k += 1;
    }
    while i < left.len() {
        items[k] = left[i].clone();
        i += 1;
        k += 1;
    }
    while j < right.len() {
        items[k] = right[j].clone();
        j += 1;
        k += 1;
    }
    Ok(())
}

/// Walks `reverts` and their undo chains and returns every landed change in
/// `repo` whose `Land` op lacked a recorded merge time.
fn legacy_in_chains(ledger: &Ledger, repo: &Repo, reverts: &[ChangeId]) -> Vec<(ChangeId, u64)> {
    let mut todo: Vec<ChangeId> = reverts.to_vec();
    let mut seen = BTreeSet::new();
    let mut legacy = Vec::new();
    while let Some(id) = todo.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(c) = ledger.change(id) else {
            continue;
        };
        if &c.repo == repo && c.landing.as_ref().is_some_and(|l| l.landed_at.is_none()) {
            legacy.push((id, c.pr));
        }
        if let Some(u) = &c.undo {
            todo.extend(u.reverts.iter().copied());
        }
    }
    legacy
}

/// Records [`Body::LandedAt`] for any historical landing in `reverts` or its
/// undo chains whose merge time wasn't stored on its original `Land` op yet,
/// so `Body::Undo` admission and future replays agree on the real merge time.
pub(super) fn record_legacy_times(
    store: &mut Store,
    repo: &Repo,
    reverts: &[ChangeId],
    merged_at_by_pr: &HashMap<u64, i64>,
) -> Result<usize, UndoError> {
    let legacy = legacy_in_chains(store.ledger(), repo, reverts);
    let mut recorded = 0;
    for (change, pr) in legacy {
        let Some(&at) = merged_at_by_pr.get(&pr) else {
            continue;
        };
        match store.record(Body::LandedAt { change, at }) {
            Ok(_) => recorded += 1,
            Err(StoreError::Invalid(Invalid::Duplicate)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(recorded)
}

/// Backfills [`Body::LandedAt`] from GitHub for any historical landing in
/// `reverts`'s undo chains that lacks a recorded merge time, when ingesting an
/// undo PR directly.
pub(crate) fn fill_legacy_times(
    store: &mut Store,
    source: &dyn Source,
    repo: &Repo,
    reverts: &[ChangeId],
) -> Result<usize, crate::ingest::IngestError> {
    let legacy = legacy_in_chains(store.ledger(), repo, reverts);
    let full = repo.to_string();
    let mut recorded = 0;
    for (change, pr_number) in legacy {
        match source.pull(&full, pr_number) {
            Ok(pr) => {
                if let Some(at) = pr.merged_at.as_deref() {
                    let at = crate::ingest::parse_merge_time(at)?;
                    match store.record(Body::LandedAt { change, at }) {
                        Ok(_) => recorded += 1,
                        Err(StoreError::Invalid(Invalid::Duplicate)) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            Err(e) if e.cause() == Some(&ApiCause::HttpStatus(404)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(recorded)
}
