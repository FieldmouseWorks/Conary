//! Targeted tests for bounded candidate eviction during both full rebuilds
//! and incremental tail catch-up, plus transaction atomicity on mid-batch
//! errors.

use std::fs;
use std::io::Write;

use crate::Store;
use crate::id::{CandidateId, ChangeId, RevisionId};
use crate::ledger::CandidateLookup;
use crate::log::{self, LogError};
use crate::op::{Body, CheckKind, Member, Outcome, Repo, Verdict};

use super::super::apply::{evictions, peak_candidates, with_threshold};
use super::super::{IndexError, LedgerIndex};
use super::{actor, assert_equivalent, commit, key, repo, setup_store, tree};

fn append_red_release_cycles(
    store: &mut Store,
    r: &Repo,
    change: ChangeId,
    rev: RevisionId,
    start_idx: usize,
    count: usize,
    base_at: i64,
) -> Vec<String> {
    let mut expected_commits = Vec::with_capacity(count);
    for i in 0..count {
        let n = start_idx + i;
        let cand = CandidateId::new().unwrap();
        let commit_hex = format!("{n:040x}");
        let cand_commit = commit_hex.parse().unwrap();
        expected_commits.push(commit_hex);
        let t = base_at + (i as i64) * 50;
        let ops = [
            Body::Join {
                change,
                revision: rev,
                alone: false,
                raised: Vec::new(),
            },
            Body::Candidate {
                candidate: cand,
                repo: r.clone(),
                trunk: "main".into(),
                base: commit("1"),
                changes: vec![Member {
                    change,
                    revision: rev,
                }],
                commit: cand_commit,
                tree: tree("d"),
                of: None,
            },
            Body::CandidateEvidence {
                candidate: cand,
                kind: CheckKind::Ci,
                check: format!("gate-{n}"),
                result: Outcome::Fail,
                source: format!("https://github.com/o/r/runs/{n}"),
                attest: None,
            },
            Body::Verdict {
                candidate: cand,
                verdict: Verdict::Red,
            },
            Body::Release { candidate: cand },
        ];
        for (j, body) in ops.into_iter().enumerate() {
            store.record_at(body, t + j as i64).unwrap();
        }
    }
    expected_commits
}

#[test]
fn candidate_cache_eviction_bounds_cold_rebuild_and_incremental_catch_up() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let mut store = setup_store(&ledger_dir);
    let r = repo("o/r");

    // Only 2 distinct changes — far below the change eviction cap — so any
    // eviction must come from candidate cache pressure.
    let c1 = ChangeId::new().unwrap();
    let c2 = ChangeId::new().unwrap();
    let rev1 = RevisionId::new(&commit("1"), &commit("2"));
    for (i, body) in [
        Body::Observe {
            change: c1,
            repo: r.clone(),
            pr: 1,
            author: actor("alice", Some("sess-1")),
        },
        Body::Revision {
            change: c1,
            base: commit("1"),
            head: commit("2"),
        },
        Body::Observe {
            change: c2,
            repo: r.clone(),
            pr: 2,
            author: actor("bob", None),
        },
    ]
    .into_iter()
    .enumerate()
    {
        store.record_at(body, 100 + i as i64).unwrap();
    }

    let mut all_commits = append_red_release_cycles(&mut store, &r, c1, rev1, 1, 35, 1_000);
    let head1 = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head1, "a1").unwrap();

    // 1. Cold rebuild with cap=8 across 35 candidates -> evicts multiple times
    //    while keeping peak cached candidates strictly <= 8.
    let public = key().verifying_key();
    let index = with_threshold(8, || {
        let idx = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
        assert!(
            evictions() >= 4,
            "expected repeated candidate evictions during cold rebuild, got {}",
            evictions()
        );
        assert!(
            peak_candidates() <= 8,
            "candidate cache exceeded cap during cold rebuild: {}",
            peak_candidates()
        );
        idx
    });
    assert_equivalent(store.ledger(), &index, &["o/r"], &[&"d".repeat(40)]);

    // 2. Append 30 more candidate cycles (150 ops) and catch up incrementally
    //    with cap=8 -> verifies incremental path ran, evicted repeatedly, kept
    //    peak <= 8, and matches in-memory Ledger identically.
    let more = append_red_release_cycles(&mut store, &r, c1, rev1, 36, 30, 10_000);
    all_commits.extend(more);
    let head2 = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head2, "a2").unwrap();

    with_threshold(8, || {
        let before = log::lines_read();
        index.refresh().unwrap();
        assert_eq!(
            log::lines_read() - before,
            30 * 5,
            "incremental catch-up should read only newly appended ops"
        );
        assert!(
            evictions() >= 3,
            "expected repeated candidate evictions during incremental catch-up, got {}",
            evictions()
        );
        assert!(
            peak_candidates() <= 8,
            "candidate cache exceeded cap during incremental catch-up: {}",
            peak_candidates()
        );
    });

    // Verify newest-first candidate ordering across all 65 candidates.
    let mut expected_rev = all_commits.clone();
    expected_rev.reverse();
    assert_eq!(
        CandidateLookup::candidate_commits_for_tree(&index, &r, &"d".repeat(40)).unwrap(),
        expected_rev
    );
    assert_equivalent(store.ledger(), &index, &["o/r"], &[&"d".repeat(40)]);

    // 3. Atomicity check: mid-batch eviction inside incremental catch-up rolls
    //    back completely if a trailing appended line is corrupt.
    let before_count = CandidateLookup::candidate_commits_for_tree(&index, &r, &"d".repeat(40))
        .unwrap()
        .len();
    assert_eq!(before_count, 65);

    append_red_release_cycles(&mut store, &r, c1, rev1, 66, 20, 20_000);
    let log_file = log::log_path(&ledger_dir);
    let mut f = fs::File::options().append(true).open(&log_file).unwrap();
    f.write_all(b"not-valid-json\n").unwrap();
    drop(f);

    let err = with_threshold(8, || {
        let res = index.refresh();
        assert!(
            evictions() >= 2,
            "expected mid-batch eviction before corrupt trailing line"
        );
        res
    })
    .unwrap_err();
    assert!(
        matches!(err, IndexError::Log(LogError::Corrupt { .. })),
        "expected Corrupt, got {err:?}"
    );
    // Transaction rolled back cleanly: none of the 20 uncommitted candidates leaked.
    assert_eq!(
        CandidateLookup::candidate_commits_for_tree(&index, &r, &"d".repeat(40))
            .unwrap()
            .len(),
        65
    );
}

#[test]
fn release_buried_behind_many_candidates_stays_bounded_without_retaining_scan() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let mut store = setup_store(&ledger_dir);
    let r = repo("o/r");

    let c1 = ChangeId::new().unwrap();
    let c2 = ChangeId::new().unwrap();
    let rev1 = RevisionId::new(&commit("1"), &commit("2"));
    let rev2 = RevisionId::new(&commit("1"), &commit("3"));
    let buried_red = CandidateId::new().unwrap();

    // Observe c1 and c2, then put c1 red alone and leave it held while c2
    // produces many newer non-matching candidates in the same train.
    for (i, body) in [
        Body::Observe {
            change: c1,
            repo: r.clone(),
            pr: 1,
            author: actor("alice", Some("sess-1")),
        },
        Body::Revision {
            change: c1,
            base: commit("1"),
            head: commit("2"),
        },
        Body::Observe {
            change: c2,
            repo: r.clone(),
            pr: 2,
            author: actor("bob", None),
        },
        Body::Revision {
            change: c2,
            base: commit("1"),
            head: commit("3"),
        },
        Body::Join {
            change: c1,
            revision: rev1,
            alone: false,
            raised: Vec::new(),
        },
        Body::Candidate {
            candidate: buried_red,
            repo: r.clone(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![Member {
                change: c1,
                revision: rev1,
            }],
            commit: commit("a"),
            tree: tree("e"),
            of: None,
        },
        Body::Verdict {
            candidate: buried_red,
            verdict: Verdict::Red,
        },
    ]
    .into_iter()
    .enumerate()
    {
        store.record_at(body, 100 + i as i64).unwrap();
    }

    // Bury `buried_red` behind 30 newer non-matching candidates (far over cap=8).
    append_red_release_cycles(&mut store, &r, c2, rev2, 1, 30, 1_000);
    // Release `buried_red` in the initial log so cold rebuild exercises scanning
    // past all 30 newer candidates without retaining them.
    store
        .record_at(
            Body::Release {
                candidate: buried_red,
            },
            10_000,
        )
        .unwrap();
    let head1 = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head1, "a1").unwrap();

    let public = key().verifying_key();
    let index = with_threshold(8, || {
        let idx = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
        assert!(
            evictions() >= 3,
            "expected repeated candidate evictions during cold rebuild, got {}",
            evictions()
        );
        assert!(
            peak_candidates() <= 8,
            "Body::Release scan must not retain non-matching candidates past cap=8, peaked at {}",
            peak_candidates()
        );
        idx
    });
    assert_equivalent(
        store.ledger(),
        &index,
        &["o/r"],
        &[&"d".repeat(40), &"e".repeat(40)],
    );

    // Repeat via incremental catch-up: put c1 red alone again, bury it behind
    // 25 more candidates (flushed/evicted), then release it in a fresh refresh.
    let buried_red_2 = CandidateId::new().unwrap();
    for (i, body) in [
        Body::Join {
            change: c1,
            revision: rev1,
            alone: false,
            raised: Vec::new(),
        },
        Body::Candidate {
            candidate: buried_red_2,
            repo: r.clone(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![Member {
                change: c1,
                revision: rev1,
            }],
            commit: commit("b"),
            tree: tree("e"),
            of: None,
        },
        Body::Verdict {
            candidate: buried_red_2,
            verdict: Verdict::Red,
        },
    ]
    .into_iter()
    .enumerate()
    {
        store.record_at(body, 20_000 + i as i64).unwrap();
    }
    append_red_release_cycles(&mut store, &r, c2, rev2, 31, 25, 21_000);
    let head2 = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head2, "a2").unwrap();
    with_threshold(8, || {
        index.refresh().unwrap();
        assert!(peak_candidates() <= 8);
    });

    // Stale `buried_red` is superseded by newer `buried_red_2` for (c1, rev1):
    // both in-memory `Store::record_at` and SQLite-backed `LedgerIndex` replay
    // must reject releasing `buried_red`.
    assert!(
        store
            .record_at(
                Body::Release {
                    candidate: buried_red
                },
                29_999
            )
            .is_err()
    );
    let bad_ledger = dir.path().join("bad-ledger");
    let bad_index = dir.path().join("bad-index");
    fs::create_dir_all(&bad_ledger).unwrap();
    for entry in fs::read_dir(&ledger_dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            fs::copy(entry.path(), bad_ledger.join(entry.file_name())).unwrap();
        }
    }
    let bad_lock = log::Lock::take(&bad_ledger).unwrap();
    let (mut bad_log, _) = log::OpLog::open(bad_lock, key(), None).unwrap();
    let (mut bad_writer, _) = bad_log.writer().unwrap();
    bad_writer
        .append(
            Body::Release {
                candidate: buried_red,
            },
            29_999,
        )
        .unwrap();
    drop(bad_writer);
    drop(bad_log);
    let bad_err = with_threshold(8, || LedgerIndex::open(&bad_ledger, &bad_index, public))
        .err()
        .unwrap();
    assert!(
        matches!(bad_err, IndexError::Invalid(_)),
        "expected IndexError::Invalid for superseded Release, got {bad_err:?}"
    );

    // Now release `buried_red_2` in its own incremental refresh so all 25 newer
    // candidates live only in SQLite and must be peeked without entering the cache.
    store
        .record_at(
            Body::Release {
                candidate: buried_red_2,
            },
            30_000,
        )
        .unwrap();
    let head3 = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head3, "a3").unwrap();
    with_threshold(8, || {
        index.refresh().unwrap();
        assert!(
            peak_candidates() <= 2,
            "single Body::Release refresh should cache only the released candidate, peaked at {}",
            peak_candidates()
        );
    });
    assert_equivalent(
        store.ledger(),
        &index,
        &["o/r"],
        &[&"d".repeat(40), &"e".repeat(40)],
    );
}

#[test]
fn rebuild_at_rebuilds_missing_corrupt_and_existing_in_single_pass() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let mut store = setup_store(&ledger_dir);
    let r = repo("o/r");

    let c1 = ChangeId::new().unwrap();
    let rev1 = RevisionId::new(&commit("1"), &commit("2"));
    for (i, body) in [
        Body::Observe {
            change: c1,
            repo: r.clone(),
            pr: 1,
            author: actor("alice", Some("sess-1")),
        },
        Body::Revision {
            change: c1,
            base: commit("1"),
            head: commit("2"),
        },
    ]
    .into_iter()
    .enumerate()
    {
        store.record_at(body, 100 + i as i64).unwrap();
    }
    append_red_release_cycles(&mut store, &r, c1, rev1, 1, 3, 1_000);
    let head = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head, "a1").unwrap();

    let expected_ops = 2 + 3 * 5;
    let public = key().verifying_key();

    // 1. Missing index: single streaming pass (no initial open/refresh double pass).
    let before = log::lines_read();
    let st = LedgerIndex::rebuild_at(&ledger_dir, &index_dir, public).unwrap();
    assert_eq!(log::lines_read() - before, expected_ops);
    assert_eq!(st.freshness, super::super::Freshness::Fresh);
    assert_eq!(st.ops, Some(expected_ops));
    assert!(index_dir.join(super::super::TAG).is_file());
    assert!(super::super::verify(&index_dir, &ledger_dir, &public).ok);

    // 2. Corrupt index DB: single streaming pass recovers cleanly.
    fs::write(index_dir.join(super::super::DB), b"not-a-sqlite-database").unwrap();
    let before = log::lines_read();
    let st = LedgerIndex::rebuild_at(&ledger_dir, &index_dir, public).unwrap();
    assert_eq!(log::lines_read() - before, expected_ops);
    assert_eq!(st.freshness, super::super::Freshness::Fresh);
    assert_eq!(st.ops, Some(expected_ops));
    assert!(super::super::verify(&index_dir, &ledger_dir, &public).ok);

    // 3. Existing fresh index: still performs exactly one forced rebuild pass.
    let before = log::lines_read();
    let st = LedgerIndex::rebuild_at(&ledger_dir, &index_dir, public).unwrap();
    assert_eq!(log::lines_read() - before, expected_ops);
    assert_eq!(st.freshness, super::super::Freshness::Fresh);
    assert_eq!(st.ops, Some(expected_ops));

    let opened = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    assert_equivalent(store.ledger(), &opened, &["o/r"], &[&"d".repeat(40)]);
}

#[test]
fn red_alone_uses_partial_index_without_deserializing_candidate_history() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let mut store = setup_store(&ledger_dir);
    let r = repo("o/r");

    // c1: red alone (older cand1_old released, then newer cand1_latest held red) -> MUST match cand1_latest.
    // c2: generates 40 non-matching red/released cycles burying c1 deep in history.
    // c3: red alone, then closed -> MUST NOT appear in red_alone.
    // c4: red alone at rev4a, then pushed new revision rev4b -> MUST NOT appear in red_alone.
    // c5 + c6: multi-change red candidate (splits, never red alone) -> MUST NOT match.
    let c1 = ChangeId::new().unwrap();
    let c2 = ChangeId::new().unwrap();
    let c3 = ChangeId::new().unwrap();
    let c4 = ChangeId::new().unwrap();
    let c5 = ChangeId::new().unwrap();
    let c6 = ChangeId::new().unwrap();

    let rev1 = RevisionId::new(&commit("1"), &commit("2"));
    let rev2 = RevisionId::new(&commit("1"), &commit("3"));
    let rev3 = RevisionId::new(&commit("1"), &commit("4"));
    let rev4a = RevisionId::new(&commit("1"), &commit("5"));
    let rev5 = RevisionId::new(&commit("1"), &commit("7"));
    let rev6 = RevisionId::new(&commit("1"), &commit("8"));

    let cand1_old = CandidateId::new().unwrap();
    let cand1_latest = CandidateId::new().unwrap();
    let cand3 = CandidateId::new().unwrap();
    let cand4 = CandidateId::new().unwrap();
    let cand_multi = CandidateId::new().unwrap();

    let ops = [
        Body::Observe {
            change: c1,
            repo: r.clone(),
            pr: 1,
            author: actor("alice", None),
        },
        Body::Revision {
            change: c1,
            base: commit("1"),
            head: commit("2"),
        },
        Body::Observe {
            change: c2,
            repo: r.clone(),
            pr: 2,
            author: actor("bob", None),
        },
        Body::Revision {
            change: c2,
            base: commit("1"),
            head: commit("3"),
        },
        Body::Observe {
            change: c3,
            repo: r.clone(),
            pr: 3,
            author: actor("carol", None),
        },
        Body::Revision {
            change: c3,
            base: commit("1"),
            head: commit("4"),
        },
        Body::Observe {
            change: c4,
            repo: r.clone(),
            pr: 4,
            author: actor("dave", None),
        },
        Body::Revision {
            change: c4,
            base: commit("1"),
            head: commit("5"),
        },
        Body::Observe {
            change: c5,
            repo: r.clone(),
            pr: 5,
            author: actor("eve", None),
        },
        Body::Revision {
            change: c5,
            base: commit("1"),
            head: commit("7"),
        },
        Body::Observe {
            change: c6,
            repo: r.clone(),
            pr: 6,
            author: actor("frank", None),
        },
        Body::Revision {
            change: c6,
            base: commit("1"),
            head: commit("8"),
        },
        // c1 older red-alone candidate, released.
        Body::Join {
            change: c1,
            revision: rev1,
            alone: false,
            raised: Vec::new(),
        },
        Body::Candidate {
            candidate: cand1_old,
            repo: r.clone(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![Member {
                change: c1,
                revision: rev1,
            }],
            commit: commit("a"),
            tree: tree("1"),
            of: None,
        },
        Body::Verdict {
            candidate: cand1_old,
            verdict: Verdict::Red,
        },
        Body::Release {
            candidate: cand1_old,
        },
        // c1 newer red-alone candidate, stays held red.
        Body::Join {
            change: c1,
            revision: rev1,
            alone: false,
            raised: Vec::new(),
        },
        Body::Candidate {
            candidate: cand1_latest,
            repo: r.clone(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![Member {
                change: c1,
                revision: rev1,
            }],
            commit: commit("b"),
            tree: tree("2"),
            of: None,
        },
        Body::Verdict {
            candidate: cand1_latest,
            verdict: Verdict::Red,
        },
        // c3 red alone, then closed.
        Body::Join {
            change: c3,
            revision: rev3,
            alone: false,
            raised: Vec::new(),
        },
        Body::Candidate {
            candidate: cand3,
            repo: r.clone(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![Member {
                change: c3,
                revision: rev3,
            }],
            commit: commit("c"),
            tree: tree("3"),
            of: None,
        },
        Body::Verdict {
            candidate: cand3,
            verdict: Verdict::Red,
        },
        Body::Close { change: c3 },
        // c4 red alone at rev4a, then updated to a new revision.
        Body::Join {
            change: c4,
            revision: rev4a,
            alone: false,
            raised: Vec::new(),
        },
        Body::Candidate {
            candidate: cand4,
            repo: r.clone(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![Member {
                change: c4,
                revision: rev4a,
            }],
            commit: commit("e"),
            tree: tree("4"),
            of: None,
        },
        Body::Verdict {
            candidate: cand4,
            verdict: Verdict::Red,
        },
        Body::Revision {
            change: c4,
            base: commit("1"),
            head: commit("6"),
        },
        // Multi-change red candidate (c5 + c6) — must NOT populate sole_change_id.
        Body::Join {
            change: c5,
            revision: rev5,
            alone: false,
            raised: Vec::new(),
        },
        Body::Join {
            change: c6,
            revision: rev6,
            alone: false,
            raised: Vec::new(),
        },
        Body::Candidate {
            candidate: cand_multi,
            repo: r.clone(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![
                Member {
                    change: c5,
                    revision: rev5,
                },
                Member {
                    change: c6,
                    revision: rev6,
                },
            ],
            commit: commit("f"),
            tree: tree("5"),
            of: None,
        },
        Body::Verdict {
            candidate: cand_multi,
            verdict: Verdict::Red,
        },
        Body::Leave {
            change: c5,
            why: crate::op::Left::Unready,
            trunk: None,
        },
        Body::Leave {
            change: c6,
            why: crate::op::Left::Unready,
            trunk: None,
        },
    ];
    for (i, body) in ops.into_iter().enumerate() {
        store.record_at(body, 100 + i as i64).unwrap();
    }

    // Bury cand1_latest behind 40 unrelated candidates.
    append_red_release_cycles(&mut store, &r, c2, rev2, 1, 40, 2_000);
    let head = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head, "a1").unwrap();

    let public = key().verifying_key();
    let index = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    let expected = store.ledger().red_alone(&r);
    assert_eq!(expected, vec![cand1_latest]);
    assert_eq!(index.red_alone(&r).unwrap(), expected);
    assert_equivalent(store.ledger(), &index, &["o/r"], &[&"d".repeat(40)]);
    drop(index);

    // Inspect SQLite directly to verify:
    // 1. EXPLAIN QUERY PLAN uses the partial `candidates_red_alone` index.
    // 2. `query_red_alone` never deserializes `candidates.data_json` (even if
    //    every candidate row's JSON payload is corrupted in place).
    let conn = rusqlite::Connection::open(index_dir.join(super::super::DB)).unwrap();
    let plan: Vec<String> = conn
        .prepare(
            "EXPLAIN QUERY PLAN
             SELECT id FROM candidates
             WHERE repo = ?1 COLLATE NOCASE
               AND sole_change_id = ?2
               AND sole_revision = ?3
               AND is_red = 1
             ORDER BY seq DESC
             LIMIT 1",
        )
        .unwrap()
        .query_map(
            rusqlite::params![r.to_string(), c1.to_string(), rev1.to_string()],
            |row| row.get::<_, String>(3),
        )
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        plan.iter().any(|p| p.contains("candidates_red_alone")),
        "expected query plan to use candidates_red_alone index, got: {plan:?}"
    );

    conn.execute("UPDATE candidates SET data_json = '{corrupt'", [])
        .unwrap();
    let got = super::super::query::query_red_alone(&conn, &r).unwrap();
    assert_eq!(got, vec![cand1_latest]);
}
