//! The index over a log rotated into sealed segments: built cold from them,
//! and caught up across a rotation from wherever it stopped.

use super::*;
use crate::index::catch_up::rebuilds;
use crate::log::Rotation;

fn observe(pr: u64) -> Body {
    Body::Observe {
        change: ChangeId::new().unwrap(),
        repo: repo("o/r"),
        pr,
        author: actor("alice", None),
    }
}

fn assert_indexes(index: &LedgerIndex, store: &Store, case: &str) {
    assert_equivalent(store.ledger(), index, &["o/r"], &["1"]);
    let status = admin::status(
        index.index_dir(),
        index.ledger_dir(),
        &key().verifying_key(),
    );
    let head = store.head().map(|h| h.seq as u64);
    assert_eq!(status.freshness, Freshness::Fresh, "{case}");
    assert_eq!(status.head_seq, head, "{case}");
    assert_eq!(status.ops, head, "{case}");
    let verified = admin::verify(
        index.index_dir(),
        index.ledger_dir(),
        &key().verifying_key(),
    );
    assert!(verified.ok, "{case}: {verified:?}");
}

#[test]
fn the_index_catches_up_across_rotations_without_a_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let mut store = setup_store(&ledger_dir);
    store.set_rotation(Rotation {
        max_bytes: u64::MAX,
        max_ops: 3,
    });
    let public = key().verifying_key();
    let index = LedgerIndex::open(&ledger_dir, &dir.path().join("index"), public).unwrap();
    let built = rebuilds();
    let mut pr = 0;
    // Each op read as it's written: the index's head is the last op sealed
    // when the next rotation runs. Every other op: it's inside the segment
    // sealed. Seven at a time: two rotations between reads.
    for (step, writes) in [(1, 9), (2, 8), (7, 21)] {
        for _ in 0..writes / step {
            for _ in 0..step {
                pr += 1;
                store.record(observe(pr)).unwrap();
            }
            index.refresh().unwrap();
            assert_indexes(&index, &store, &format!("{pr} ops, read every {step}"));
        }
    }
    assert_eq!(rebuilds(), built, "every catch-up was incremental");
    let manifest = log::Manifest::load(&ledger_dir, &key().verifying_key())
        .unwrap()
        .unwrap();
    assert!(manifest.segments.len() >= 10);

    // Built cold, from the segments and the active log.
    let cold = LedgerIndex::open(&ledger_dir, &dir.path().join("cold"), public).unwrap();
    assert_indexes(&cold, &store, "cold");
    assert_eq!(rebuilds(), built + 1);
    // And when a rotation left the active log uncut.
    pr += 1;
    store.record(observe(pr)).unwrap();
    store.crash_rotation_at(log::RotationStep::Committed);
    assert!(store.rotate().is_err());
    let uncut = LedgerIndex::open(&ledger_dir, &dir.path().join("uncut"), public).unwrap();
    assert_equivalent(store.ledger(), &uncut, &["o/r"], &["1"]);
    index.refresh().unwrap();
    assert_equivalent(store.ledger(), &index, &["o/r"], &["1"]);
    // The next writer cuts it: both catch up again.
    let mut again = Store::open(Lock::take(&ledger_dir).unwrap(), key(), None).unwrap();
    pr += 1;
    again.record(observe(pr)).unwrap();
    for index in [&index, &uncut] {
        index.refresh().unwrap();
        assert_indexes(index, &again, "after the cut");
    }
}

#[test]
fn an_index_whose_head_isnt_sealed_is_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let mut store = setup_store(&ledger_dir);
    let public = key().verifying_key();
    for pr in 1..=3 {
        store.record(observe(pr)).unwrap();
    }
    store.rotate().unwrap().unwrap();
    let index = LedgerIndex::open(&ledger_dir, &dir.path().join("index"), public).unwrap();
    // The log replaced with another ledger's, under the same key: its seal
    // doesn't hold what the index read.
    let other = tempfile::tempdir().unwrap();
    let mut elsewhere = setup_store(other.path());
    for pr in 1..=5 {
        elsewhere.record(observe(pr)).unwrap();
    }
    elsewhere.rotate().unwrap().unwrap();
    for name in ["ops.jsonl", "manifest.json", "anchor"] {
        fs::copy(other.path().join(name), ledger_dir.join(name)).unwrap();
    }
    for sub in ["segments", "checkpoints"] {
        fs::remove_dir_all(ledger_dir.join(sub)).unwrap();
        fs::create_dir(ledger_dir.join(sub)).unwrap();
        for entry in fs::read_dir(other.path().join(sub)).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), ledger_dir.join(sub).join(entry.file_name())).unwrap();
        }
    }
    let before = rebuilds();
    index.refresh().unwrap();
    assert_eq!(rebuilds(), before + 1);
    assert_equivalent(elsewhere.ledger(), &index, &["o/r"], &["1"]);
}
