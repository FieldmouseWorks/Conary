//! A pass that reads the ledger lock-free writes what degraded only on the
//! change as it decided on it: another writer's op about the change since
//! (a class the policy alone raised to R2, a new revision) refuses the
//! write, which appends nothing and leaves the op the pass observed as it
//! was, so its merge still refuses too.

use super::*;
use crate::anchor;
use crate::flow::Reading;
use crate::sim::{Hub, REMI};
use conary_core::ledger::Change;
use conary_core::op::{Actor, ActorKind, Body};
use conary_core::{ChangeId, Class, log};
use std::cell::Cell;
use std::path::PathBuf;

const TRUNK: &str = "1111111111111111111111111111111111111111";
const ANCHOR: &str = "conary-test/ledger";
const PR: u64 = 3;

fn head(n: u64) -> String {
    format!("{n:0>40}")
}

/// An anchored ledger holding PR 3 of [`REMI`] at head 3 on trunk.
struct Fixture {
    _dir: tempfile::TempDir,
    dir: PathBuf,
    hub: Hub,
    public: VerifyingKey,
    repo: Repo,
    change: ChangeId,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_owned();
        let hub = Hub::new(REMI, TRUNK);
        anchor::init(&dir, &log::key_path(&dir), &hub, ANCHOR).unwrap();
        let public = log::load_public_key(&log::public_path(&log::key_path(&dir))).unwrap();
        let repo: Repo = REMI.parse().unwrap();
        let change = ChangeId::new().unwrap();
        let f = Self {
            _dir: tmp,
            dir,
            hub,
            public,
            repo,
            change,
        };
        f.other_writer(|store| {
            store
                .record(Body::Observe {
                    change,
                    repo: f.repo.clone(),
                    pr: PR,
                    author: Actor {
                        kind: ActorKind::Person,
                        login: "someone".into(),
                        id: None,
                        session: None,
                    },
                })
                .unwrap();
            store
                .record(Body::Revision {
                    change,
                    base: TRUNK.parse().unwrap(),
                    head: head(3).parse().unwrap(),
                })
                .unwrap();
            let revision = store.ledger().change(change).unwrap().current.unwrap();
            store
                .record(Body::Classify {
                    change,
                    revision,
                    class: Class::R1,
                    because: None,
                    docs: false,
                    policy: "policy".into(),
                    raised: vec![],
                })
                .unwrap();
        });
        f
    }

    /// Another writer: opens against the anchor, writes, publishes.
    fn other_writer(&self, write: impl FnOnce(&mut Store)) {
        let key = log::load_signing_key(&log::key_path(&self.dir)).unwrap();
        let mut other = anchor::open(&self.dir, key, &self.hub, ANCHOR).unwrap();
        write(&mut other.store);
        other.publish(&self.hub).unwrap();
    }

    /// Another writer classes the change R2 by the policy alone: no label
    /// raised it, so nothing but the change's last op says so.
    fn r2_by_policy(&self) {
        self.other_writer(|store| {
            let said = store
                .ledger()
                .change(self.change)
                .unwrap()
                .classes
                .last()
                .unwrap()
                .clone();
            store
                .record(Body::Classify {
                    change: self.change,
                    revision: said.revision,
                    class: Class::R2,
                    because: Some("it's R2".into()),
                    docs: false,
                    policy: said.policy,
                    raised: vec![],
                })
                .unwrap();
        });
    }

    /// Another writer records the PR's new head.
    fn pushed(&self) {
        self.other_writer(|store| {
            store
                .record(Body::Revision {
                    change: self.change,
                    base: TRUNK.parse().unwrap(),
                    head: head(4).parse().unwrap(),
                })
                .unwrap();
        });
    }

    fn degraded(&self, read: Reading) {
        self.other_writer(|store| {
            let revision = store.ledger().change(self.change).unwrap().current.unwrap();
            store
                .record(Body::Degraded {
                    change: self.change,
                    revision,
                    what: Degraded::Read { read },
                    why: "prior".into(),
                })
                .unwrap();
        });
    }

    fn ops(&self) -> Vec<conary_core::op::Op> {
        log::read(&self.dir, &self.public, None).unwrap()
    }

    /// The change's last op, as a pass reading the ledger now observes it.
    fn last(&self) -> Option<OpId> {
        Kept::new(&self.dir)
            .read(&self.public)
            .unwrap()
            .by_pr(&self.repo, PR)
            .and_then(Change::last)
    }

    /// [`LedgerAccess::record_degraded`] as an `events::Runtime` pass makes
    /// it, its store opened on demand against the anchor and published
    /// after. `between` runs as another writer once the store is open,
    /// before the write. How many times the store was opened, and what the
    /// write said.
    fn record(
        &self,
        seen: &[Degradation],
        ran: impl Fn(&Degraded) -> bool,
        observed: &mut Option<Option<OpId>>,
        between: impl FnOnce(&Self),
    ) -> (usize, Result<()>) {
        let kept = Kept::new(&self.dir);
        let opened = Cell::new(0);
        let mut between = Some(between);
        let mut hook = |write: &mut dyn FnMut(&mut Store)| -> Result<()> {
            opened.set(opened.get() + 1);
            let key = log::load_signing_key(&log::key_path(&self.dir))?;
            let mut anchored = anchor::open(&self.dir, key, &self.hub, ANCHOR)?;
            if let Some(between) = between.take() {
                between(self);
            }
            write(&mut anchored.store);
            anchored.publish(&self.hub)?;
            kept.keep(anchored.store);
            Ok(())
        };
        let mut access = LedgerAccess::OnDemand {
            kept: &kept,
            public: &self.public,
            write: Some(&mut hook),
            fatal: None,
        };
        let said = access
            .record_degraded(&self.repo, PR, seen, ran, Some(observed))
            .unwrap();
        assert!(access.take_fatal().is_none());
        (opened.get(), said)
    }
}

fn pushes() -> Vec<Degradation> {
    vec![Degradation {
        what: Degraded::Read {
            read: Reading::Pushes,
        },
        why: "GitHub's error".into(),
        since: None,
    }]
}

fn degraded_ops(ops: &[conary_core::op::Op]) -> usize {
    ops.iter()
        .filter(|o| matches!(o.op.body, Body::Degraded { .. }))
        .count()
}

fn restored_ops(ops: &[conary_core::op::Op]) -> usize {
    ops.iter()
        .filter(|o| matches!(o.op.body, Body::Restored { .. }))
        .count()
}

/// With no other writer since the pass read the change, what degraded is
/// recorded against its current revision, and the pass observes its own op.
#[test]
fn a_degraded_read_with_no_writer_since_is_recorded_and_observed() {
    let f = Fixture::new();
    let read = f.last();
    let mut observed = Some(read);
    let (opened, said) = f.record(&pushes(), |_| false, &mut observed, |_| ());
    said.unwrap();
    assert_eq!(opened, 1);
    let ops = f.ops();
    let last = ops.last().unwrap();
    assert!(
        matches!(&last.op.body, Body::Degraded { change, what, .. }
            if *change == f.change && *what == pushes()[0].what),
        "{last:?}"
    );
    assert_eq!(observed, Some(Some(last.id)));
    assert_ne!(observed, Some(read));
}

/// A class the policy alone raised to R2 since the pass read the change:
/// nothing is appended, and the pass still observes the op it decided on,
/// which `Step::Merge` no longer finds the change's last.
#[test]
fn a_degraded_read_after_another_writer_classed_it_r2_appends_nothing() {
    let f = Fixture::new();
    let read = f.last();
    let mut observed = Some(read);
    f.r2_by_policy();
    let before = f.ops();
    let (_, said) = f.record(&pushes(), |_| false, &mut observed, |_| ());
    assert_eq!(said.unwrap_err().to_string(), OVERTAKEN);
    let after = f.ops();
    assert_eq!(after.len(), before.len(), "{after:?}");
    assert_eq!(degraded_ops(&after), 0);
    assert_eq!(observed, Some(read));
    assert_ne!(f.last(), read);
}

/// A new revision recorded since the pass read the change: what the pass
/// met of the revision it read is never written against the new one.
#[test]
fn a_degraded_read_after_another_writer_recorded_a_new_head_appends_nothing() {
    let f = Fixture::new();
    let read = f.last();
    let mut observed = Some(read);
    f.pushed();
    let before = f.ops();
    let (_, said) = f.record(&pushes(), |_| false, &mut observed, |_| ());
    assert_eq!(said.unwrap_err().to_string(), OVERTAKEN);
    let after = f.ops();
    assert_eq!(after.len(), before.len(), "{after:?}");
    assert_eq!(degraded_ops(&after), 0);
    assert_eq!(observed, Some(read));
}

/// Clearing what degraded before is a write like any other: refused, with
/// nothing restored, once another writer has written about the change.
#[test]
fn a_restore_after_another_writer_classed_it_r2_appends_nothing() {
    let f = Fixture::new();
    f.degraded(Reading::Pause);
    let read = f.last();
    let mut observed = Some(read);
    f.r2_by_policy();
    let before = f.ops();
    let (_, said) = f.record(&[], |_| true, &mut observed, |_| ());
    assert_eq!(said.unwrap_err().to_string(), OVERTAKEN);
    let after = f.ops();
    assert_eq!(after.len(), before.len(), "{after:?}");
    assert_eq!(restored_ops(&after), 0);
    assert_eq!(observed, Some(read));
}

/// Another writer's op that lands after the store opens and before the
/// write is caught by the look made under the same hold as the append.
#[test]
fn a_degraded_read_overtaken_after_the_store_opened_appends_nothing() {
    let f = Fixture::new();
    let read = f.last();
    let mut observed = Some(read);
    let (opened, said) = f.record(&pushes(), |_| false, &mut observed, Fixture::r2_by_policy);
    assert_eq!(opened, 1);
    assert_eq!(said.unwrap_err().to_string(), OVERTAKEN);
    let ops = f.ops();
    assert_eq!(degraded_ops(&ops), 0);
    assert!(
        matches!(
            ops.last().unwrap().op.body,
            Body::Classify {
                class: Class::R2,
                ..
            }
        ),
        "{:?}",
        ops.last()
    );
    assert_eq!(observed, Some(read));
}

/// What the ledger already holds needs no write: the store isn't opened,
/// so the writer lock isn't taken, overtaken or not.
#[test]
fn a_degraded_read_the_ledger_already_holds_takes_no_lock() {
    let f = Fixture::new();
    f.degraded(Reading::Pushes);
    let read = f.last();
    let mut observed = Some(read);
    f.r2_by_policy();
    let before = f.ops();
    let (opened, said) = f.record(&pushes(), |_| false, &mut observed, |_| ());
    said.unwrap();
    assert_eq!(opened, 0);
    assert_eq!(f.ops().len(), before.len());
    assert_eq!(observed, Some(read));
}
