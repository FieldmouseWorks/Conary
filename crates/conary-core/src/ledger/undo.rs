//! Undo in the ledger (burrow's `docs/CANON.md`): an undo is a change of
//! its own, whose PR reverts landed changes in its repo. It's recorded with
//! what it reverts and what asked for it, and once it lands they're
//! reverted, until it's undone in turn.

use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use super::{Change, Invalid, Ledger, Status};
use crate::id::{ChangeId, CommitId};
use crate::op::{Asked, Body, Repo};

/// What an undo change reverts, and what asked for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Undo {
    pub reverts: Vec<ChangeId>,
    pub asked: Asked,
    /// Absent only on historical undo operations.
    pub reason: Option<String>,
    pub at: i64,
}

impl Ledger {
    /// An undo's record is refused unless every change it reverts landed in
    /// its repo, has no other undo open or landed (while this one isn't
    /// closed), is what `asked` names
    /// (each the session's, or each landed after the time), and doesn't
    /// lead back to the undo through what its own undos revert.
    pub(super) fn check_undo(
        &self,
        change: ChangeId,
        reverts: &[ChangeId],
        asked: &Asked,
        reason: Option<&str>,
    ) -> Result<(), Invalid> {
        if let Some(reason) = reason {
            crate::op::undo_reason(reason).map_err(|_| Invalid::UndoReason)?;
        }
        let undo = self.existing(change)?;
        if let Some(was) = &undo.undo {
            return Err(
                if (&was.reverts[..], &was.asked, was.reason.as_deref()) == (reverts, asked, reason)
                {
                    Invalid::Duplicate
                } else {
                    Invalid::AlreadyUndo
                },
            );
        }
        if reverts.is_empty() {
            return Err(Invalid::NothingToUndo);
        }
        if matches!(asked, Asked::Change) && reverts.len() > 1 {
            return Err(Invalid::NotAsked(reverts[1]));
        }
        let mut named = BTreeSet::from([change]);
        for &id in reverts {
            if !named.insert(id) {
                return Err(Invalid::UndoRepeats(id));
            }
            let c = self.existing(id)?;
            // A cycle of undos would leave each reverted only while it isn't.
            if self.reverts_down_to(id, change) {
                return Err(Invalid::UndoCycle(id));
            }
            if c.repo != undo.repo {
                return Err(Invalid::OtherRepo(id));
            }
            let Some(landing) = &c.landing else {
                return Err(Invalid::NotLandedYet(id));
            };
            // One closed without landing reverts nothing, so it's recorded
            // whatever else has taken its place; it can't reopen beside that.
            if !matches!(undo.status(), Status::Closed)
                && let Some(by) = self.undo_of(id)
            {
                return Err(Invalid::AlreadyUndone { change: id, by });
            }
            let asked_for = match asked {
                Asked::Change => true,
                Asked::Actor { session } => c.author.session.as_ref() == Some(session),
                Asked::Since { since } => landing.at > *since,
            };
            if !asked_for {
                return Err(Invalid::NotAsked(id));
            }
        }
        Ok(())
    }

    /// Additional rules a new undo op is held to on admission (beyond
    /// [`Self::check_undo`], which historical signed logs still replay under):
    /// a time-based or session-based undo may only revert changes that have a
    /// net effect within what was asked for (not a finished rollback), and
    /// time-based admission uses trunk-order-bounded landing times.
    pub(super) fn admit_undo(
        &self,
        change: ChangeId,
        reverts: &[ChangeId],
        asked: &Asked,
    ) -> Result<(), Invalid> {
        let repo = &self.existing(change)?.repo;
        match asked {
            Asked::Change => Ok(()),
            Asked::Actor { session } => {
                let in_scope = |c: &Change| c.author.session.as_deref() == Some(session.as_str());
                for &id in reverts {
                    if !self.net_in_scope(id, &in_scope) {
                        return Err(Invalid::NotAsked(id));
                    }
                }
                Ok(())
            }
            Asked::Since { since } => {
                let times = self.effective_landing_times(repo);
                let in_scope = |c: &Change| times.get(&c.id).copied().is_some_and(|t| t > *since);
                for &id in reverts {
                    if !self.net_in_scope(id, &in_scope) {
                        return Err(Invalid::NotAsked(id));
                    }
                }
                Ok(())
            }
        }
    }

    /// Whether `id` has a net effect among the landings `in_scope` names,
    /// taking each original change and its undo chain together.
    ///
    /// An original landed change is net-in-scope iff `in_scope` matches it. A
    /// landed undo `u` is net-in-scope iff `in_scope` matches `u` and at least
    /// one change it reverts was not net-in-scope: reverting an in-scope change
    /// cancels it out, while reverting an out-of-scope change (such as a
    /// pre-cutoff change undone after the cutoff) flips it out of its prior
    /// state and does have a net effect.
    pub fn net_in_scope(&self, id: ChangeId, in_scope: &dyn Fn(&Change) -> bool) -> bool {
        fn eval(
            ledger: &Ledger,
            id: ChangeId,
            in_scope: &dyn Fn(&Change) -> bool,
            memo: &mut HashMap<ChangeId, bool>,
        ) -> bool {
            if let Some(&cached) = memo.get(&id) {
                return cached;
            }
            let Some(c) = ledger.change(id) else {
                return false;
            };
            if c.landing.is_none() || !in_scope(c) {
                memo.insert(id, false);
                return false;
            }
            let net = match &c.undo {
                None => true,
                Some(undo) => undo
                    .reverts
                    .iter()
                    .any(|&r| !eval(ledger, r, in_scope, memo)),
            };
            memo.insert(id, net);
            net
        }
        eval(self, id, in_scope, &mut HashMap::new())
    }

    /// Every landed change in `repo`, grouped into disjoint linear chains
    /// oldest-first by trunk's `before -> after` commit links (bridging any
    /// unique `Outside` op that names its `before`). A fork, join or gap
    /// starts a separate chain.
    pub fn trunk_chains(&self, repo: &Repo) -> Vec<Vec<ChangeId>> {
        let landed: Vec<&Change> = self
            .changes()
            .filter(|c| &c.repo == repo && c.landing.is_some())
            .collect();
        let mut by_before: HashMap<&CommitId, Vec<ChangeId>> = HashMap::new();
        for c in &landed {
            let l = c.landing.as_ref().expect("filtered landed");
            by_before.entry(&l.before).or_default().push(c.id);
        }
        let mut outside_next: HashMap<&CommitId, Vec<&CommitId>> = HashMap::new();
        for o in &self.outside {
            if &o.repo == repo
                && let Some(before) = &o.before
            {
                let nexts = outside_next.entry(before).or_default();
                if !nexts.contains(&&o.after) {
                    nexts.push(&o.after);
                }
            }
        }
        let next_landing = |start: ChangeId| -> Option<ChangeId> {
            let mut at = &self.changes[&start].landing.as_ref().expect("landed").after;
            let mut visited = BTreeSet::from([at]);
            loop {
                let lands = by_before.get(at).map_or(&[][..], Vec::as_slice);
                let outs = outside_next.get(at).map_or(&[][..], Vec::as_slice);
                match (lands, outs) {
                    ([next], []) => return (*next != start).then_some(*next),
                    ([], [next_commit]) => {
                        if !visited.insert(next_commit) {
                            return None;
                        }
                        at = next_commit;
                    }
                    _ => return None,
                }
            }
        };
        let mut raw_next: HashMap<ChangeId, ChangeId> = HashMap::new();
        let mut in_degree: HashMap<ChangeId, usize> = HashMap::new();
        for c in &landed {
            if let Some(next) = next_landing(c.id) {
                raw_next.insert(c.id, next);
                *in_degree.entry(next).or_default() += 1;
            }
        }
        let mut next_of: HashMap<ChangeId, ChangeId> = HashMap::new();
        let mut has_prev: BTreeSet<ChangeId> = BTreeSet::new();
        for (from, to) in raw_next {
            if in_degree.get(&to) == Some(&1) {
                next_of.insert(from, to);
                has_prev.insert(to);
            }
        }
        let mut chains = Vec::new();
        let mut placed = BTreeSet::new();
        for c in &landed {
            if has_prev.contains(&c.id) || placed.contains(&c.id) {
                continue;
            }
            let mut chain = Vec::new();
            let mut cur = Some(c.id);
            while let Some(id) = cur {
                if !placed.insert(id) {
                    break;
                }
                chain.push(id);
                cur = next_of.get(&id).copied();
            }
            if !chain.is_empty() {
                chains.push(chain);
            }
        }
        for c in &landed {
            if placed.insert(c.id) {
                chains.push(vec![c.id]);
            }
        }
        chains
    }

    /// Each landed change's effective landing time in `repo`: its recorded
    /// merge time when known, or for a historical landing whose `at` is only
    /// its ingestion timestamp, bounded above by any later landing in the same
    /// trunk chain.
    pub fn effective_landing_times(&self, repo: &Repo) -> HashMap<ChangeId, i64> {
        let mut times = HashMap::new();
        for chain in self.trunk_chains(repo) {
            let mut upper: Option<i64> = None;
            for id in chain.into_iter().rev() {
                let l = self.changes[&id].landing.as_ref().expect("landed");
                let t = match l.landed_at {
                    Some(t) => t,
                    None => upper.map_or(l.at, |u| l.at.min(u)),
                };
                upper = Some(upper.map_or(t, |u| u.min(t)));
                times.insert(id, t);
            }
        }
        times
    }

    /// The undo of `id` that's open or has landed, if any. A change takes
    /// one at a time, and once one has landed it's the only one: undoing
    /// it, and undoing that in turn, is how the change goes back and forth,
    /// so no undo it was reverted by can come back into effect beside
    /// another. Only one closed without landing makes way for the next.
    pub fn undo_of(&self, id: ChangeId) -> Option<ChangeId> {
        self.changes.get(&id)?.undone_by.iter().copied().find(|u| {
            let u = &self.changes[u];
            !matches!(u.status(), Status::Closed)
        })
    }

    /// Whether `to` is `from`, or what `from`'s undo reverts, followed down.
    fn reverts_down_to(&self, from: ChangeId, to: ChangeId) -> bool {
        let mut todo = vec![from];
        let mut seen = BTreeSet::new();
        while let Some(id) = todo.pop() {
            if id == to {
                return true;
            }
            if seen.insert(id)
                && let Some(undo) = self.changes.get(&id).and_then(|c| c.undo.as_ref())
            {
                todo.extend(undo.reverts.iter().copied());
            }
        }
        false
    }

    /// A closed undo reopens only while what it reverts has taken no other
    /// undo since: two open would race to revert it.
    pub(super) fn check_reopen(&self, change: ChangeId) -> Result<(), Invalid> {
        let Some(undo) = &self.existing(change)?.undo else {
            return Ok(());
        };
        for &id in &undo.reverts {
            if let Some(by) = self.undo_of(id) {
                return Err(Invalid::AlreadyUndone { change: id, by });
            }
        }
        Ok(())
    }

    /// Applies an undo op [`Ledger::check`] has accepted: `true` if it was
    /// one.
    pub(super) fn apply_undo(&mut self, body: &Body, at: i64) -> bool {
        let Body::Undo {
            change,
            reverts,
            asked,
            reason,
        } = body
        else {
            return false;
        };
        for id in reverts {
            let c = self.changes.get_mut(id).expect("check knows it");
            c.undone_by.push(*change);
        }
        let undo = self.changes.get_mut(change).expect("check knows it");
        undo.undo = Some(Undo {
            reverts: reverts.clone(),
            asked: asked.clone(),
            reason: reason.clone(),
            at,
        });
        // Recorded after its PR landed, it's in effect already.
        if undo.landing.is_some() {
            self.landed_undo(*change);
        }
        true
    }

    /// Once `change` lands, what it reverts is reverted, if it's an undo.
    pub(super) fn landed_undo(&mut self, change: ChangeId) {
        if let Some(undo) = &self.changes[&change].undo {
            self.settle(undo.reverts.clone());
        }
    }

    /// Brings each change's reverted state in line with its undos: reverted
    /// by the newest landed undo of it that's in effect, if any. A change
    /// whose state moves is an undo's effect moving too, so what that undo
    /// reverts is settled in turn: an undo of an undo puts its changes back.
    fn settle(&mut self, mut todo: Vec<ChangeId>) {
        while let Some(id) = todo.pop() {
            let c = &self.changes[&id];
            let now = c.undone_by.iter().rev().copied().find(|u| {
                let u = &self.changes[u];
                u.landing.is_some() && u.reverted_by.is_none()
            });
            if now == c.reverted_by {
                continue;
            }
            let c = self.changes.get_mut(&id).expect("it's in the ledger");
            c.reverted_by = now;
            if let Some(undo) = &c.undo {
                todo.extend(undo.reverts.iter().copied());
            }
        }
    }
}

#[cfg(test)]
#[path = "undo/tests.rs"]
mod tests;
