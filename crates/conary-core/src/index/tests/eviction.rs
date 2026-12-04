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
