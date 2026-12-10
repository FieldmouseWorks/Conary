//! The index over a log rotated into sealed segments: built cold from them,
//! and caught up across a rotation from wherever it stopped.

use std::path::Path;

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
    let base = sealed(index.ledger_dir()).map_or(0, |b| b.seq as u64);
    let head = head.unwrap_or(0);
    assert_eq!(status.ops, Some(head - base), "{case}");
    assert_eq!(ops_window(index), (head - base, base + 1, head), "{case}");
    let verified = admin::verify(
        index.index_dir(),
        index.ledger_dir(),
        &key().verifying_key(),
    );
    assert!(verified.ok, "{case}: {verified:?}");
}

/// The last op the manifest at `ledger_dir` seals.
fn sealed(ledger_dir: &Path) -> Option<log::Anchor> {
    log::Manifest::load(ledger_dir, &key().verifying_key())
        .unwrap()
        .as_ref()
        .and_then(log::Manifest::base)
}

/// The `ops` table's row count and its first and last seq, `(0, base + 1,
/// base)` read as empty.
fn ops_window(index: &LedgerIndex) -> (u64, u64, u64) {
    let conn = Connection::open(index.index_dir().join(DB)).unwrap();
    let (count, min, max): (i64, Option<i64>, Option<i64>) = conn
        .query_row("SELECT count(*), min(seq), max(seq) FROM ops", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    let base = sealed(index.ledger_dir()).map_or(0, |b| b.seq as i64);
    (
        count as u64,
        min.unwrap_or(base + 1) as u64,
        max.unwrap_or(base) as u64,
    )
}

/// Every sealed op's anchor, in order.
fn sealed_ops(ledger_dir: &Path) -> Vec<log::Anchor> {
    let key = key().verifying_key();
    let manifest = log::Manifest::load(ledger_dir, &key).unwrap();
    let mut ops = Vec::new();
    log::active::sealed_after(ledger_dir, &key, manifest.as_ref(), None, |seq, op| {
        ops.push(log::Anchor { seq, op: op.id });
        Ok::<(), LogError>(())
    })
    .unwrap();
    ops
}

fn set_anchor(ledger_dir: &Path, anchor: log::Anchor) {
    fs::write(log::anchor_path(ledger_dir), format!("{anchor} c9\n")).unwrap();
}

#[test]
fn ops_lists_only_what_follows_the_base_and_an_empty_active_log_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let mut store = setup_store(&ledger_dir);
    let public = key().verifying_key();
    for pr in 1..=5 {
        store.record(observe(pr)).unwrap();
    }
    store.rotate().unwrap().unwrap();
    // Nothing after the base: the head is the base, `ops` is empty.
    let index = LedgerIndex::open(&ledger_dir, &dir.path().join("index"), public).unwrap();
    assert_eq!(sealed(&ledger_dir).unwrap().seq, 5);
    assert_eq!(ops_window(&index), (0, 6, 5));
    assert_indexes(&index, &store, "head at the base");
    for pr in 6..=8 {
        store.record(observe(pr)).unwrap();
    }
    let cold = LedgerIndex::open(&ledger_dir, &dir.path().join("cold"), public).unwrap();
    assert_eq!(ops_window(&cold), (3, 6, 8));
    assert_indexes(&cold, &store, "three after the base");

    // The head or the base disagreeing with what `ops` lists fails verify.
    let conn = Connection::open(cold.index_dir().join(DB)).unwrap();
    conn.execute("UPDATE meta SET base_seq = 4", []).unwrap();
    let verified = admin::verify(cold.index_dir(), &ledger_dir, &public);
    assert!(!verified.head_ok, "{verified:?}");
    conn.execute("UPDATE meta SET base_seq = 9", []).unwrap();
    let verified = admin::verify(cold.index_dir(), &ledger_dir, &public);
    assert!(!verified.head_ok, "{verified:?}");
    conn.execute("UPDATE meta SET base_seq = 5", []).unwrap();
    conn.execute("INSERT INTO ops (seq, op_id, at) SELECT 5, 'x', 0", [])
        .unwrap();
    let verified = admin::verify(cold.index_dir(), &ledger_dir, &public);
    assert!(!verified.head_ok, "{verified:?}");
    conn.execute("DELETE FROM ops WHERE seq = 5", []).unwrap();
    assert!(admin::verify(cold.index_dir(), &ledger_dir, &public).head_ok);
    // A row at or below the base in place of one after it keeps the count and
    // the head, yet `ops` no longer lists exactly what follows the base: one
    // at the base, and one left from before the rotation.
    for (stale, replaced) in [(5, 6), (2, 7)] {
        let (op_id, at): (String, i64) = conn
            .query_row(
                "SELECT op_id, at FROM ops WHERE seq = ?1",
                [replaced],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        conn.execute("UPDATE ops SET seq = ?1 WHERE seq = ?2", [stale, replaced])
            .unwrap();
        assert_eq!(ops_window(&cold).0, 3);
        let verified = admin::verify(cold.index_dir(), &ledger_dir, &public);
        assert!(
            !verified.head_ok,
            "row {stale} for {replaced}: {verified:?}"
        );
        conn.execute("UPDATE ops SET seq = ?1 WHERE seq = ?2", [replaced, stale])
            .unwrap();
        let restored: (String, i64) = conn
            .query_row(
                "SELECT op_id, at FROM ops WHERE seq = ?1",
                [replaced],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(restored, (op_id, at));
        assert!(admin::verify(cold.index_dir(), &ledger_dir, &public).head_ok);
    }
    // With nothing after the base, the head must be the base.
    let conn = Connection::open(index.index_dir().join(DB)).unwrap();
    let other = sealed_ops(&ledger_dir)[2].op.to_string();
    conn.execute("UPDATE meta SET head_op_id = ?1", [other])
        .unwrap();
    let verified = admin::verify(index.index_dir(), &ledger_dir, &public);
    assert!(!verified.head_ok, "{verified:?}");
}

#[test]
fn anchors_at_or_below_the_base_are_checked_against_the_segments() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let mut store = setup_store(&ledger_dir);
    store.set_rotation(Rotation {
        max_bytes: u64::MAX,
        max_ops: 3,
    });
    let public = key().verifying_key();
    for pr in 1..=8 {
        store.record(observe(pr)).unwrap();
    }
    let sealed_ops = sealed_ops(&ledger_dir);
    assert_eq!(sealed(&ledger_dir), sealed_ops.last().copied());
    assert_eq!(sealed_ops.len(), 6);
    let index_dir = dir.path().join("index");
    let index = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    // Found: inside an older segment, at a segment's last op, at the base.
    for a in [sealed_ops[1], sealed_ops[2], sealed_ops[5]] {
        set_anchor(&ledger_dir, a);
        let verified = admin::verify(&index_dir, &ledger_dir, &public);
        assert!(verified.anchor_ok, "{a}: {verified:?}");
        index.refresh().unwrap();
        assert!(admin::verify(&index_dir, &ledger_dir, &public).ok, "{a}");
        LedgerIndex::open(
            &ledger_dir,
            &dir.path().join(format!("at{}", a.seq)),
            public,
        )
        .unwrap();
    }
    // Mismatched: another op's id at the seq, below the base and at it.
    for (at, id) in [(1, 0), (2, 1), (5, 4)] {
        let a = log::Anchor {
            seq: sealed_ops[at].seq,
            op: sealed_ops[id].op,
        };
        set_anchor(&ledger_dir, a);
        let verified = admin::verify(&index_dir, &ledger_dir, &public);
        assert!(!verified.anchor_ok, "{a}: {verified:?}");
        assert!(index.refresh().is_err(), "{a}");
        assert!(
            LedgerIndex::open(&ledger_dir, &dir.path().join(format!("bad{at}")), public).is_err(),
            "{a}"
        );
    }
    // Missing: the segment holding it is gone.
    set_anchor(&ledger_dir, sealed_ops[1]);
    index.refresh().unwrap();
    for entry in fs::read_dir(ledger_dir.join("segments")).unwrap() {
        fs::remove_file(entry.unwrap().path()).unwrap();
    }
    let verified = admin::verify(&index_dir, &ledger_dir, &public);
    assert!(!verified.anchor_ok, "{verified:?}");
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
