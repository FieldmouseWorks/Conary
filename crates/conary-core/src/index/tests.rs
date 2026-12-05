use std::fs;
use std::io::Write;

use ed25519_dalek::SigningKey;
use rusqlite::Connection;
use serde_json::json;

use crate::id::{CandidateId, ChangeId, CommitId, RevisionId, TreeId};
use crate::ledger::{CandidateLookup, Ledger, Status};
use crate::log::{self, Lock, LogError};
use crate::notes::{self, Links};
use crate::op::{
    Actor, ActorKind, Asked, Attest, Authority, Body, CheckKind, Degraded, Left, Member, Outcome,
    Repo, Verdict,
};
use crate::policy::Class;
use crate::{Store, rpc};

use super::*;

mod eviction;
mod hardening;
mod segments;

fn key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

fn commit(c: &str) -> CommitId {
    c.repeat(40 / c.len()).parse().unwrap()
}

fn tree(c: &str) -> TreeId {
    c.repeat(40 / c.len()).parse().unwrap()
}

fn repo(s: &str) -> Repo {
    s.parse().unwrap()
}

fn actor(login: &str, session: Option<&str>) -> Actor {
    Actor {
        kind: if session.is_some() {
            ActorKind::Agent
        } else {
            ActorKind::Person
        },
        login: login.into(),
        id: Some(42),
        session: session.map(Into::into),
    }
}

fn setup_store(dir: &Path) -> Store {
    let lock = Lock::take(dir).unwrap();
    log::save_anchor(&lock, None, "c0").unwrap();
    Store::open(lock, key(), None).unwrap()
}

/// Asserts that every RPC query, candidate lookup, and train query on `index`
/// produces the exact same result as on the in-memory `ledger`.
fn assert_equivalent(ledger: &Ledger, index: &LedgerIndex, repos: &[&str], trees: &[&str]) {
    // 1. change.list across all filter combinations.
    let list_queries = [
        json!({}),
        json!({"repo": repos[0]}),
        json!({"repo": repos[0].to_uppercase()}),
        json!({"session": "sess-1"}),
        json!({"since": 0}),
        json!({"since": i64::MAX}),
        json!({"status": "open"}),
        json!({"status": "closed"}),
        json!({"status": "landed"}),
        json!({"status": "reverted"}),
    ];
    for params in &list_queries {
        let expected = rpc::call(ledger, "change.list", params).unwrap();
        let actual = rpc::call_source(index, "change.list", params).unwrap();
        assert_eq!(actual, expected, "change.list mismatch for {params}");
    }

    // 2. change.get by id and by repo+pr, plus evidence.query for every change.
    for c in ledger.changes() {
        let by_id_params = json!({"change": c.id.to_string()});
        assert_eq!(
            rpc::call_source(index, "change.get", &by_id_params).unwrap(),
            rpc::call(ledger, "change.get", &by_id_params).unwrap(),
            "change.get by id mismatch for {}",
            c.id
        );
        let by_pr_params = json!({"repo": c.repo.to_string().to_uppercase(), "pr": c.pr});
        assert_eq!(
            rpc::call_source(index, "change.get", &by_pr_params).unwrap(),
            rpc::call(ledger, "change.get", &by_pr_params).unwrap(),
            "change.get by pr mismatch for {}#{}",
            c.repo,
            c.pr
        );
        let ev_all = json!({"change": c.id.to_string()});
        assert_eq!(
            rpc::call_source(index, "evidence.query", &ev_all).unwrap(),
            rpc::call(ledger, "evidence.query", &ev_all).unwrap(),
            "evidence.query all mismatch for {}",
            c.id
        );
        for rev in &c.revisions {
            let ev_rev = json!({"change": c.id.to_string(), "revision": rev.id.to_string()});
            assert_eq!(
                rpc::call_source(index, "evidence.query", &ev_rev).unwrap(),
                rpc::call(ledger, "evidence.query", &ev_rev).unwrap(),
                "evidence.query rev mismatch for {}",
                c.id
            );
        }
    }

    // Missing change returns null for change.get and evidence.query.
    let missing_id = ChangeId::new().unwrap();
    assert_eq!(
        rpc::call_source(
            index,
            "change.get",
            &json!({"change": missing_id.to_string()})
        )
        .unwrap(),
        rpc::call(
            ledger,
            "change.get",
            &json!({"change": missing_id.to_string()})
        )
        .unwrap(),
    );
    assert_eq!(
        rpc::call_source(
            index,
            "evidence.query",
            &json!({"change": missing_id.to_string()})
        )
        .unwrap(),
        rpc::call(
            ledger,
            "evidence.query",
            &json!({"change": missing_id.to_string()})
        )
        .unwrap(),
    );

    // 3. landings, candidate_commits_for_tree, train, red_alone.
    for r in repos {
        let parsed = repo(r);
        let params = json!({"repo": r.to_uppercase()});
        assert_eq!(
            rpc::call_source(index, "landings", &params).unwrap(),
            rpc::call(ledger, "landings", &params).unwrap(),
            "landings mismatch for {r}"
        );
        assert_eq!(
            index.landings(&parsed, Links::Left).unwrap(),
            notes::landed(ledger, &parsed, Links::Left).collect::<Vec<_>>(),
            "landings Links::Left mismatch for {r}"
        );
        for t in trees {
            assert_eq!(
                CandidateLookup::candidate_commits_for_tree(index, &parsed, t).unwrap(),
                CandidateLookup::candidate_commits_for_tree(ledger, &parsed, t).unwrap(),
                "candidate_commits_for_tree mismatch for {r} {t}"
            );
        }
        assert_eq!(
            index.train(&parsed).unwrap(),
            ledger.train(&parsed).cloned(),
            "train mismatch for {r}"
        );
        assert_eq!(
            index.red_alone(&parsed).unwrap(),
            ledger.red_alone(&parsed),
            "red_alone mismatch for {r}"
        );
    }
}

#[test]
fn differential_all_op_types_cold_and_incremental() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let mut store = setup_store(&ledger_dir);
    let r = repo("FieldmouseWorks/Conary");

    let c1 = ChangeId::new().unwrap();
    let c2 = ChangeId::new().unwrap();
    let c3 = ChangeId::new().unwrap();
    let c4 = ChangeId::new().unwrap();
    let c5 = ChangeId::new().unwrap();
    let c6 = ChangeId::new().unwrap();
    let cand1 = CandidateId::new().unwrap();
    let cand2 = CandidateId::new().unwrap();
    let cand3 = CandidateId::new().unwrap();
    let cand4 = CandidateId::new().unwrap();
    let cand5 = CandidateId::new().unwrap();
    let rev1a = RevisionId::new(&commit("1"), &commit("2"));
    let rev1b = RevisionId::new(&commit("1"), &commit("3"));
    let rev2 = RevisionId::new(&commit("1"), &commit("4"));
    let rev4 = RevisionId::new(&commit("6"), &commit("7"));
    let rev5 = RevisionId::new(&commit("8"), &commit("9"));
    let rev6 = RevisionId::new(&commit("a"), &commit("b"));

    // Batch 1: Observe, Intent (twice), Revision, Classify, Evidence (unattested + attested),
    // Degraded + Restored, Join, Leave (Conflict/Empty/Refused/Below/Unready), Candidate,
    // CandidateEvidence, Verdict (Green/Red/Dropped), Release, Land (through train + historical),
    // Finish, Outside.
    let batch1 = vec![
        Body::Observe {
            change: c1,
            repo: r.clone(),
            pr: 1,
            author: actor("alice", Some("sess-1")),
        },
        Body::Intent {
            change: c1,
            summary: "index: initial draft".into(),
            body: "temporary draft body".into(),
            task: Some("FieldmouseWorks/Conary#10".into()),
        },
        Body::Intent {
            change: c1,
            summary: "index: add SQLite ledger index".into(),
            body: "streams ops.jsonl into WAL tables with FTS5 search".into(),
            task: Some("FieldmouseWorks/Conary#11".into()),
        },
        Body::Revision {
            change: c1,
            base: commit("1"),
            head: commit("2"),
        },
        Body::Revision {
            change: c1,
            base: commit("1"),
            head: commit("3"),
        },
        // Return to rev1a (re-uses existing revision without duplicating).
        Body::Revision {
            change: c1,
            base: commit("1"),
            head: commit("2"),
        },
        Body::Revision {
            change: c1,
            base: commit("1"),
            head: commit("3"),
        },
        Body::Classify {
            change: c1,
            revision: rev1b,
            class: Class::R1,
            because: None,
            docs: false,
            policy: "pol1".into(),
            raised: vec!["review".into()],
        },
        Body::Evidence {
            change: c1,
            revision: rev1a,
            kind: CheckKind::Ci,
            check: "cargo".into(),
            result: Outcome::Fail,
            source: "https://github.com/FieldmouseWorks/Conary/runs/1".into(),
            attest: None,
        },
        Body::Evidence {
            change: c1,
            revision: rev1b,
            kind: CheckKind::Ci,
            check: "cargo".into(),
            result: Outcome::Pass,
            source: "https://github.com/FieldmouseWorks/Conary/runs/2".into(),
            attest: Some(Attest::Service {
                statement: "stmt".into(),
                key: "k".into(),
                signature: "s".into(),
            }),
        },
        Body::Degraded {
            change: c1,
            revision: rev1b,
            what: Degraded::Record,
            why: "transient read error".into(),
        },
        Body::Restored {
            change: c1,
            revision: rev1b,
            what: Degraded::Record,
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
            head: commit("4"),
        },
        Body::Join {
            change: c1,
            revision: rev1b,
            alone: false,
            raised: vec!["review".into()],
        },
        Body::Join {
            change: c2,
            revision: rev2,
            alone: false,
            raised: Vec::new(),
        },
        // Candidate 1 with c1 + c2 goes Red -> splits.
        Body::Candidate {
            candidate: cand1,
            repo: r.clone(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![
                Member {
                    change: c1,
                    revision: rev1b,
                },
                Member {
                    change: c2,
                    revision: rev2,
                },
            ],
            commit: commit("c"),
            tree: tree("d"),
            of: None,
        },
        Body::CandidateEvidence {
            candidate: cand1,
            kind: CheckKind::Ci,
            check: "gate".into(),
            result: Outcome::Fail,
            source: "https://github.com/FieldmouseWorks/Conary/runs/3".into(),
            attest: None,
        },
        Body::Verdict {
            candidate: cand1,
            verdict: Verdict::Red,
        },
        // First half: c1 alone, goes Green, lands, finishes.
        Body::Candidate {
            candidate: cand2,
            repo: r.clone(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![Member {
                change: c1,
                revision: rev1b,
            }],
            commit: commit("e"),
            tree: tree("f"),
            of: Some(cand1),
        },
        Body::Verdict {
            candidate: cand2,
            verdict: Verdict::Green,
        },
        Body::Land {
            change: c1,
            revision: rev1b,
            before: commit("1"),
            after: commit("6"),
            by: Authority::Status {
                login: "steward".into(),
                id: Some(9),
            },
            landed_at: None,
        },
        Body::Finish {
            candidate: cand2,
            tree: tree("f"),
        },
        // Second half: c2 alone, goes Red -> held Red.
        Body::Candidate {
            candidate: cand3,
            repo: r.clone(),
            trunk: "main".into(),
            base: commit("6"),
            changes: vec![Member {
                change: c2,
                revision: rev2,
            }],
            commit: commit("0"),
            tree: tree("d"), // same tree as cand1 to test newest-first ordering!
            of: Some(cand1),
        },
        Body::Verdict {
            candidate: cand3,
            verdict: Verdict::Red,
        },
    ];
    for (i, body) in batch1.into_iter().enumerate() {
        store.record_at(body, 1_000 + i as i64 * 10).unwrap();
    }
    let head1 = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head1, "a1").unwrap();

    // Cold build index and verify exact equivalence + CACHEDIR.TAG placement.
    let index = LedgerIndex::open(&ledger_dir, &index_dir, key().verifying_key()).unwrap();
    assert!(index_dir.join(TAG).is_file());
    assert!(!ledger_dir.join(TAG).exists());
    assert_equivalent(
        store.ledger(),
        &index,
        &["FieldmouseWorks/Conary", "other/repo"],
        &[&"d".repeat(40), &"f".repeat(40), &"9".repeat(40)],
    );

    // Zero bytes read on unchanged stamp.
    let before = log::lines_read();
    index.refresh().unwrap();
    assert_eq!(log::lines_read() - before, 0);

    // Batch 2 (incremental catch-up!): LandedAt, Release, Re-join, Leave(Below/Empty/Unready),
    // Close, Reopen, Outside, Undo (c4 reverts c1 -> lands -> c1 becomes Reverted;
    // c5 reverts c4 -> lands -> c1 returns to Landed!), Dropped candidate.
    let batch2 = vec![
        Body::LandedAt {
            change: c1,
            at: 5_000,
        },
        Body::Release { candidate: cand3 },
        Body::Join {
            change: c2,
            revision: rev2,
            alone: false,
            raised: Vec::new(),
        },
        Body::Leave {
            change: c2,
            why: Left::Below,
            trunk: None,
        },
        Body::Candidate {
            candidate: cand4,
            repo: r.clone(),
            trunk: "main".into(),
            base: commit("6"),
            changes: vec![Member {
                change: c2,
                revision: rev2,
            }],
            commit: commit("a"),
            tree: tree("d"), // third candidate on tree "d"
            of: None,
        },
        Body::Verdict {
            candidate: cand4,
            verdict: Verdict::Dropped,
        },
        Body::Leave {
            change: c2,
            why: Left::Unready,
            trunk: None,
        },
        Body::Close { change: c2 },
        Body::Observe {
            change: c3,
            repo: r.clone(),
            pr: 3,
            author: actor("carol", Some("sess-2")),
        },
        Body::Revision {
            change: c3,
            base: commit("1"),
            head: commit("5"),
        },
        Body::Close { change: c3 },
        Body::Reopen { change: c3 },
        Body::Outside {
            repo: repo("fieldmouseworks/conary"), // different case!
            before: Some(commit("6")),
            after: commit("8"),
        },
        // Undo c1 with c4.
        Body::Observe {
            change: c4,
            repo: r.clone(),
            pr: 4,
            author: actor("alice", Some("sess-1")),
        },
        Body::Intent {
            change: c4,
            summary: "revert: undo index".into(),
            body: "rollback body".into(),
            task: None,
        },
        Body::Revision {
            change: c4,
            base: commit("6"),
            head: commit("7"),
        },
        Body::Undo {
            change: c4,
            reverts: vec![c1],
            asked: Asked::Change,
            reason: Some("regression in production".into()),
        },
        Body::Land {
            change: c4,
            revision: rev4,
            before: commit("8"),
            after: commit("9"),
            by: Authority::Status {
                login: "steward".into(),
                id: Some(9),
            },
            landed_at: Some(9_000),
        },
        // Undo of undo (c5 reverts c4), closed then reopened then landed!
        Body::Observe {
            change: c5,
            repo: r.clone(),
            pr: 5,
            author: actor("alice", Some("sess-1")),
        },
        Body::Revision {
            change: c5,
            base: commit("8"),
            head: commit("9"),
        },
        Body::Undo {
            change: c5,
            reverts: vec![c4],
            asked: Asked::Change,
            reason: Some("re-enable index after fix".into()),
        },
        Body::Close { change: c5 },
        Body::Reopen { change: c5 },
        Body::Land {
            change: c5,
            revision: rev5,
            before: commit("9"),
            after: commit("b"),
            by: Authority::Status {
                login: "steward".into(),
                id: Some(9),
            },
            landed_at: Some(10_000),
        },
        // Another change that stays Open with a degraded path and an in-flight candidate.
        Body::Observe {
            change: c6,
            repo: r.clone(),
            pr: 6,
            author: actor("dave", None),
        },
        Body::Revision {
            change: c6,
            base: commit("a"),
            head: commit("b"),
        },
        Body::Degraded {
            change: c6,
            revision: rev6,
            what: Degraded::Lookup {
                check: "gate".into(),
            },
            why: "timeout".into(),
        },
        Body::Join {
            change: c6,
            revision: rev6,
            alone: true,
            raised: Vec::new(),
        },
        Body::Candidate {
            candidate: cand5,
            repo: r.clone(),
            trunk: "main".into(),
            base: commit("b"),
            changes: vec![Member {
                change: c6,
                revision: rev6,
            }],
            commit: commit("f"),
            tree: tree("d"),
            of: None,
        },
    ];
    let batch2_len = batch2.len() as u64;
    for (i, body) in batch2.into_iter().enumerate() {
        store.record_at(body, 2_000 + i as i64 * 10).unwrap();
    }
    let head2 = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head2, "a2").unwrap();

    // Incremental catch-up reads ONLY batch2 lines!
    let before = log::lines_read();
    index.refresh().unwrap();
    assert_eq!(
        log::lines_read() - before,
        batch2_len,
        "incremental refresh should parse only newly appended ops"
    );

    // Check candidate_commits_for_tree newest-first order (cand5 -> cand4 -> cand3 -> cand1).
    let commits = CandidateLookup::candidate_commits_for_tree(&index, &r, &"d".repeat(40)).unwrap();
    assert_eq!(
        commits,
        vec![
            "f".repeat(40),
            "a".repeat(40),
            "0".repeat(40),
            "c".repeat(40),
        ]
    );

    assert_equivalent(
        store.ledger(),
        &index,
        &["FieldmouseWorks/Conary", "other/repo"],
        &[&"d".repeat(40), &"f".repeat(40), &"9".repeat(40)],
    );

    // Also verify a fresh cold rebuild matches the incrementally-updated index.
    index.rebuild().unwrap();
    assert_equivalent(
        store.ledger(),
        &index,
        &["FieldmouseWorks/Conary", "other/repo"],
        &[&"d".repeat(40), &"f".repeat(40), &"9".repeat(40)],
    );

    // Sealed into a segment: the ledger read back from its signed
    // checkpoint is the one its ops replay to, and answers every query as
    // the index does, caught up across the rotation or built cold from it.
    store.rotate().unwrap().unwrap();
    let restored = crate::reader::read(&ledger_dir, &key().verifying_key()).unwrap();
    assert_eq!(restored.state_json(), store.ledger().state_json());
    index.refresh().unwrap();
    let cold =
        LedgerIndex::open(&ledger_dir, &dir.path().join("cold"), key().verifying_key()).unwrap();
    for index in [&index, &cold] {
        assert_equivalent(
            &restored,
            index,
            &["FieldmouseWorks/Conary", "other/repo"],
            &[&"d".repeat(40), &"f".repeat(40), &"9".repeat(40)],
        );
    }
}

#[test]
fn self_healing_and_real_log_corruption_propagation() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let mut store = setup_store(&ledger_dir);
    let r = repo("o/r");
    for pr in 1..=3 {
        store
            .record(Body::Observe {
                change: ChangeId::new().unwrap(),
                repo: r.clone(),
                pr,
                author: actor("alice", None),
            })
            .unwrap();
    }
    let head = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head, "a1").unwrap();

    let public = key().verifying_key();
    let index = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    assert_eq!(index.list(None, None, None, None).unwrap().len(), 3);
    drop(index);

    let db_path = index_dir.join(DB);

    // 1. Corrupt DB bytes -> heals cleanly.
    fs::write(&db_path, b"not a sqlite database at all").unwrap();
    let index = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    assert_eq!(index.list(None, None, None, None).unwrap().len(), 3);
    drop(index);

    // 2. Truncated DB -> heals cleanly.
    let raw = fs::read(&db_path).unwrap();
    fs::write(&db_path, &raw[..raw.len().min(100)]).unwrap();
    let index = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    assert_eq!(index.list(None, None, None, None).unwrap().len(), 3);
    drop(index);

    // 3. user_version higher (simulated rollback) -> heals cleanly.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 5)
            .unwrap();
    }
    let index = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    assert_eq!(index.list(None, None, None, None).unwrap().len(), 3);
    assert_eq!(
        admin::status(&index_dir, &ledger_dir, &public).user_version,
        Some(SCHEMA_VERSION)
    );
    drop(index);

    // 4. user_version lower (simulated upgrade) -> heals cleanly.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "user_version", 0).unwrap();
    }
    let index = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    assert_eq!(index.list(None, None, None, None).unwrap().len(), 3);
    drop(index);

    // 5. meta.complete = 0 -> heals cleanly.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("UPDATE meta SET complete = 0 WHERE id = 1", [])
            .unwrap();
    }
    let index = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    assert_eq!(index.list(None, None, None, None).unwrap().len(), 3);
    drop(index);

    // 6. Wrong verifying_key in meta -> heals cleanly.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE meta SET verifying_key = ?1 WHERE id = 1",
            ["0".repeat(64)],
        )
        .unwrap();
    }
    let index = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    assert_eq!(index.list(None, None, None, None).unwrap().len(), 3);

    // 7. Replaced ops.jsonl (new inode) -> rebuilds cleanly.
    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: r.clone(),
            pr: 4,
            author: actor("alice", None),
        })
        .unwrap();
    let log_file = log::log_path(&ledger_dir);
    let copy = ledger_dir.join("copy.jsonl");
    fs::copy(&log_file, &copy).unwrap();
    fs::rename(&copy, &log_file).unwrap();
    index.refresh().unwrap();
    assert_eq!(index.list(None, None, None, None).unwrap().len(), 4);

    // 8. Shrunk ops.jsonl (anchor reset to None) -> rebuilds cleanly.
    let original = fs::read_to_string(&log_file).unwrap();
    let (kept, _) = original.trim_end().rsplit_once('\n').unwrap();
    log::save_anchor(store.writer().unwrap().lock(), None, "a0").unwrap();
    fs::write(&log_file, format!("{kept}\n")).unwrap();
    index.refresh().unwrap();
    assert_eq!(index.list(None, None, None, None).unwrap().len(), 3);

    // 9. Unanchored ops.jsonl -> MUST return LogError::Unanchored, never mask!
    let ahead = log::Anchor {
        seq: 99,
        op: head.unwrap().op,
    };
    log::save_anchor(store.writer().unwrap().lock(), Some(ahead), "a99").unwrap();
    let err = index.refresh().unwrap_err();
    assert!(
        matches!(err, IndexError::Log(LogError::Unanchored(_))),
        "expected Unanchored, got {err:?}"
    );
    log::save_anchor(store.writer().unwrap().lock(), None, "a0").unwrap();
    index.refresh().unwrap();

    // 10. Tampered ops.jsonl -> MUST return LogError::Corrupt, never mask!
    let mut f = fs::File::options().write(true).open(&log_file).unwrap();
    let tampered = format!("{kept}\n").replacen("alice", "mallory", 1);
    f.write_all(tampered.as_bytes()).unwrap();
    drop(f);
    let err = index.refresh().unwrap_err();
    assert!(
        matches!(err, IndexError::Log(LogError::Corrupt { .. })),
        "expected Corrupt, got {err:?}"
    );
}

#[test]
fn fts5_search_updates_filters_and_special_characters() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let mut store = setup_store(&ledger_dir);

    let c1 = ChangeId::new().unwrap();
    let c2 = ChangeId::new().unwrap();
    let c3 = ChangeId::new().unwrap();
    for body in [
        Body::Observe {
            change: c1,
            repo: repo("Org/Alpha"),
            pr: 10,
            author: actor("alice", None),
        },
        Body::Intent {
            change: c1,
            summary: "cache: obsolete draft title".into(),
            body: "old body mentions zeppelin".into(),
            task: Some("Org/Alpha#1".into()),
        },
        Body::Intent {
            change: c1,
            summary: "storage: streaming BufReader log replay".into(),
            body: "eliminates whole-file buffering and adds WAL index".into(),
            task: Some("Org/Alpha#42".into()),
        },
        Body::Observe {
            change: c2,
            repo: repo("Org/Beta"),
            pr: 20,
            author: actor("bob", None),
        },
        Body::Intent {
            change: c2,
            summary: "storage: cache eviction policy".into(),
            body: "prunes stale etags beyond configured cap".into(),
            task: Some("Org/Beta#99".into()),
        },
        Body::Close { change: c2 },
        Body::Observe {
            change: c3,
            repo: repo("Org/Alpha"),
            pr: 30,
            author: actor("carol", None),
        },
        Body::Intent {
            change: c3,
            summary: "cli: add FTS5 intent search".into(),
            body: "supports quoted phrases and prefix matching".into(),
            task: None,
        },
    ] {
        store.record(body).unwrap();
    }

    let index = LedgerIndex::open(&ledger_dir, &index_dir, key().verifying_key()).unwrap();

    // Old superseded intent words must NOT match; new words MUST match.
    let stale = index.search("zeppelin", &SearchFilter::default()).unwrap();
    assert!(
        stale.is_empty(),
        "superseded intent still matched: {stale:?}"
    );

    let hits = index.search("BufReader", &SearchFilter::default()).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].change, c1);

    // Search matches task field too.
    let task_hits = index
        .search("Org/Alpha#42", &SearchFilter::default())
        .unwrap();
    assert_eq!(task_hits.len(), 1);
    assert_eq!(task_hits[0].change, c1);

    // Prefix wildcard and quoted phrase.
    let prefix = index.search("stream*", &SearchFilter::default()).unwrap();
    assert_eq!(prefix.len(), 1);
    assert_eq!(prefix[0].change, c1);

    let phrase = index
        .search("\"quoted phrases\"", &SearchFilter::default())
        .unwrap();
    assert_eq!(phrase.len(), 1);
    assert_eq!(phrase[0].change, c3);

    // Filter by repo (case-insensitive), status, and limit.
    let all_storage = index.search("storage", &SearchFilter::default()).unwrap();
    assert_eq!(all_storage.len(), 2);

    let only_beta = index
        .search(
            "storage",
            &SearchFilter {
                repo: Some(repo("org/beta")),
                status: None,
                limit: 10,
            },
        )
        .unwrap();
    assert_eq!(only_beta.len(), 1);
    assert_eq!(only_beta[0].change, c2);

    let only_closed = index
        .search(
            "storage",
            &SearchFilter {
                repo: None,
                status: Some(Status::Closed),
                limit: 10,
            },
        )
        .unwrap();
    assert_eq!(only_closed.len(), 1);
    assert_eq!(only_closed[0].change, c2);

    let limited = index
        .search(
            "storage",
            &SearchFilter {
                repo: None,
                status: None,
                limit: 1,
            },
        )
        .unwrap();
    assert_eq!(limited.len(), 1);

    // Special characters / hostile FTS5 & SQL syntax must never error or panic.
    for tricky in [
        "",
        "   ",
        "\"",
        "\"\"",
        "\"unclosed phrase",
        "---",
        "*",
        "***",
        "foo:bar",
        "summary:storage",
        "AND OR NOT",
        "()",
        "NEAR/2",
        "c++",
        "'; DROP TABLE changes; --",
        "storage\0null",
    ] {
        let res = index.search(tricky, &SearchFilter::default());
        assert!(res.is_ok(), "search failed for {tricky:?}: {res:?}");
    }
}

#[test]
fn admin_status_verify_rebuild_and_clear() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let mut store = setup_store(&ledger_dir);
    let public = key().verifying_key();

    // Before building: missing.
    let s0 = admin::status(&index_dir, &ledger_dir, &public);
    assert_eq!(s0.freshness, Freshness::Missing);
    let v0 = admin::verify(&index_dir, &ledger_dir, &public);
    assert!(!v0.ok);
    assert_eq!(v0.freshness, Freshness::Missing);

    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: repo("o/r"),
            pr: 1,
            author: actor("alice", None),
        })
        .unwrap();

    let index = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    let s1 = admin::status(&index_dir, &ledger_dir, &public);
    assert_eq!(s1.freshness, Freshness::Fresh);
    assert_eq!(s1.user_version, Some(SCHEMA_VERSION));
    assert_eq!(s1.head_seq, Some(1));
    assert_eq!(s1.changes, Some(1));
    assert_eq!(s1.ops, Some(1));
    assert_eq!(s1.candidates, Some(0));
    assert!(s1.db_bytes > 0);

    let v1 = admin::verify(&index_dir, &ledger_dir, &public);
    assert!(v1.ok, "{v1:?}");
    assert_eq!(v1.integrity_check, "ok");
    assert!(v1.prefix_ok && v1.head_ok && v1.anchor_ok);

    // Append another op -> status reports stale without mutating the DB.
    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: repo("o/r"),
            pr: 2,
            author: actor("bob", None),
        })
        .unwrap();
    let s2 = admin::status(&index_dir, &ledger_dir, &public);
    assert_eq!(s2.freshness, Freshness::Stale);
    assert_eq!(s2.head_seq, Some(1));

    // Rebuild brings it fresh.
    let s3 = index.rebuild().unwrap();
    assert_eq!(s3.freshness, Freshness::Fresh);
    assert_eq!(s3.head_seq, Some(2));
    assert_eq!(s3.changes, Some(2));

    // Clear removes the DB files.
    drop(index);
    let cleared = admin::clear(&index_dir).unwrap();
    assert!(cleared.removed);
    assert_eq!(
        admin::status(&index_dir, &ledger_dir, &public).freshness,
        Freshness::Missing
    );
}
