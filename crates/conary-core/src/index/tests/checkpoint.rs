//! Checkpoint-seeded full rebuilds of `ledger-index.db`.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use ed25519_dalek::Signer;
use rusqlite::Connection;
use serde_json::Value;

use super::*;
use crate::index::catch_up::rebuilds;
use crate::log::Rotation;

/// Generates `len` deterministic, incompressible printable ASCII bytes using
/// BLAKE3 XOF (90-char alphabet, ~6.49 bits/byte entropy, safe inside JSON).
fn incompressible(seed: u64, len: usize) -> String {
    const ALPHABET: &[u8] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!#$%&()*+,-./:;<=>?@[]^_`{|}~";
    let mut hasher = blake3::Hasher::new();
    hasher.update(&seed.to_le_bytes());
    let mut raw = vec![0u8; len];
    hasher.finalize_xof().fill(&mut raw);
    raw.into_iter()
        .map(|b| ALPHABET[(b as usize) % ALPHABET.len()] as char)
        .collect()
}

fn dir_files_bytes(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().metadata().unwrap().len())
        .sum()
}

fn read_checkpoint_parts(ledger_dir: &Path, sealed: &log::Sealed) -> (String, String) {
    let file = fs::File::open(ledger_dir.join(&sealed.file)).unwrap();
    let mut text = String::new();
    zstd::Decoder::new(file)
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    let (header, state) = text.split_once('\n').unwrap();
    (header.to_owned(), state.to_owned())
}

fn write_zstd(path: &Path, content: &str) {
    let file = fs::File::create(path).unwrap();
    let mut enc = zstd::Encoder::new(file, 3).unwrap();
    enc.include_checksum(true).unwrap();
    enc.write_all(content.as_bytes()).unwrap();
    enc.finish().unwrap().sync_all().unwrap();
}

/// Resigns a checkpoint header with `new_state` and updates `manifest.json`
/// so the header signature and manifest chain stay valid while testing
/// state-level validation (e.g. wrong `head`, duplicate `seen`, missing field,
/// signed trailing garbage).
fn replace_signed_checkpoint(ledger_dir: &Path, new_state: &str) -> log::Sealed {
    let signing = key();
    let mut manifest = log::Manifest::load(ledger_dir, &signing.verifying_key())
        .unwrap()
        .unwrap();
    let sealed = manifest.checkpoints.last_mut().unwrap();
    let mut hasher = blake3::Hasher::new();
    hasher.update(new_state.as_bytes());
    hasher.update(b"\n");
    sealed.header.state_blake3 = hasher.finalize().to_hex().to_string();
    let prev = sealed
        .header
        .prev_checkpoint
        .map_or_else(|| "none".to_owned(), |p| p.to_string());
    let prev_blake3 = sealed.header.prev_blake3.as_deref().unwrap_or("none");
    let msg = format!(
        "conary ledger checkpoint v1\nformat_version {}\nseq {}\nhead_op_id {}\nprev_checkpoint {prev}\nprev_blake3 {prev_blake3}\nsegment_blake3 {}\nmin_at {}\nmax_at {}\nstate_blake3 {}\n",
        sealed.header.format_version,
        sealed.header.seq,
        sealed.header.head_op_id,
        sealed.header.segment_blake3,
        sealed.header.min_at,
        sealed.header.max_at,
        sealed.header.state_blake3,
    );
    let sig = signing.sign(msg.as_bytes()).to_bytes();
    sealed.header.sig = sig.iter().map(|b| format!("{b:02x}")).collect();
    let header_line = serde_json::to_string(&sealed.header).unwrap();
    write_zstd(
        &ledger_dir.join(&sealed.file),
        &format!("{header_line}\n{new_state}\n"),
    );
    let updated = sealed.clone();
    fs::write(
        log::manifest_path(ledger_dir),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();
    updated
}

#[cfg(target_os = "linux")]
fn thread_rchar() -> u64 {
    let text = fs::read_to_string("/proc/thread-self/io").unwrap();
    text.lines()
        .find_map(|line| line.strip_prefix("rchar:"))
        .map(|v| v.trim().parse::<u64>().unwrap())
        .unwrap()
}

fn query_rows(conn: &Connection, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
    let mut stmt = conn.prepare(sql).unwrap();
    let cols = stmt.column_count();
    stmt.query_map([], |row| {
        let mut out = Vec::with_capacity(cols);
        for i in 0..cols {
            out.push(row.get::<_, rusqlite::types::Value>(i)?);
        }
        Ok(out)
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn candidates_by_repo(conn: &Connection) -> BTreeMap<String, Vec<Vec<rusqlite::types::Value>>> {
    let rows = query_rows(
        conn,
        "SELECT repo, id, tree, commit_id, sole_change_id, sole_revision, is_red, data_json
         FROM candidates
         ORDER BY repo COLLATE NOCASE, seq",
    );
    let mut map: BTreeMap<String, Vec<Vec<rusqlite::types::Value>>> = BTreeMap::new();
    for row in rows {
        let repo = match &row[0] {
            rusqlite::types::Value::Text(s) => s.to_lowercase(),
            other => panic!("expected text repo, got {other:?}"),
        };
        map.entry(repo).or_default().push(row);
    }
    map
}

fn assert_state_tables_match(left: &Connection, right: &Connection, case: &str) {
    for (table, sql) in [
        (
            "changes",
            "SELECT id, seq_order, repo, pr, author_json, author_session, seen,
                    status, closed, current_rev, last_op_id,
                    intent_summary, intent_body, intent_task,
                    landing_json, landing_after, undo_json, reverted_by, undone_by_json
             FROM changes ORDER BY seq_order",
        ),
        (
            "revisions",
            "SELECT change_id, ord, id, base, head, at
             FROM revisions ORDER BY change_id, ord",
        ),
        (
            "evidence",
            "SELECT change_id, ord, revision, kind, check_name, result, source, attest_json, at
             FROM evidence ORDER BY change_id, ord",
        ),
        (
            "classes",
            "SELECT change_id, ord, revision, class, because, docs, policy, raised_json, at
             FROM classes ORDER BY change_id, ord",
        ),
        (
            "degradations",
            "SELECT change_id, ord, revision, what_json, why, at, restored
             FROM degradations ORDER BY change_id, ord",
        ),
        (
            "trains",
            "SELECT repo, data_json FROM trains ORDER BY repo COLLATE NOCASE",
        ),
        (
            "outside",
            "SELECT ord, repo, before_commit, after_commit, at
             FROM outside ORDER BY ord",
        ),
        (
            "intent_fts",
            "SELECT rowid, change_id, summary, body, task
             FROM intent_fts ORDER BY rowid",
        ),
    ] {
        assert_eq!(
            query_rows(left, sql),
            query_rows(right, sql),
            "{case}: table {table} differs"
        );
    }
    assert_eq!(
        candidates_by_repo(left),
        candidates_by_repo(right),
        "{case}: candidates per-repo order/content differs"
    );
}

#[test]
fn rebuild_from_checkpoint_reads_no_sealed_segments() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let mut store = setup_store(&ledger_dir);
    store.set_rotation(Rotation {
        max_bytes: u64::MAX,
        max_ops: 6,
    });
    let r = repo("FieldmouseWorks/Conary");
    let c1 = ChangeId::new().unwrap();
    let c2 = ChangeId::new().unwrap();
    store
        .record(Body::Observe {
            change: c1,
            repo: r.clone(),
            pr: 1,
            author: actor("alice", Some("s1")),
        })
        .unwrap();
    store
        .record(Body::Observe {
            change: c2,
            repo: r.clone(),
            pr: 2,
            author: actor("bob", None),
        })
        .unwrap();

    // Rewrite intents on the same 2 changes with incompressible 2 KiB bodies
    // so sealed segments hold >> the newest checkpoint's bytes across >= 2 segments.
    for round in 0..48u64 {
        let change = if round % 2 == 0 { c1 } else { c2 };
        store
            .record(Body::Intent {
                change,
                summary: format!("round {round}"),
                body: incompressible(round + 1, 2048),
                task: Some(format!("FieldmouseWorks/Conary#{round}")),
            })
            .unwrap();
    }
    let public = key().verifying_key();
    let manifest = log::Manifest::load(&ledger_dir, &public).unwrap().unwrap();
    assert!(manifest.segments.len() >= 2);
    let sealed_bytes = dir_files_bytes(&ledger_dir.join("segments"));
    let ckpt_bytes = ledger_dir
        .join(&manifest.checkpoints.last().unwrap().file)
        .metadata()
        .unwrap()
        .len();
    assert!(
        sealed_bytes > ckpt_bytes * 4,
        "expected sealed_bytes ({sealed_bytes}) >> latest ckpt_bytes ({ckpt_bytes})"
    );

    // Anchor at base so checking it doesn't need older segments.
    let base = manifest.base().unwrap();
    log::save_anchor(store.writer().unwrap().lock(), Some(base), "base").unwrap();

    #[cfg(target_os = "linux")]
    {
        let idx_dir = dir.path().join("rchar-index");
        let before = thread_rchar();
        let idx = LedgerIndex::open(&ledger_dir, &idx_dir, public).unwrap();
        let read = thread_rchar() - before;
        assert!(
            read < sealed_bytes,
            "checkpoint-seeded rebuild read {read} bytes, expected < sealed_bytes ({sealed_bytes})"
        );
        assert_equivalent(store.ledger(), &idx, &["FieldmouseWorks/Conary"]);
        assert!(admin::verify(&idx_dir, &ledger_dir, &public).ok);
    }

    // Cold rebuild still succeeds with `segments/` completely removed.
    let segments_dir = ledger_dir.join("segments");
    fs::remove_dir_all(&segments_dir).unwrap();
    let noseg_dir = dir.path().join("no-segments-index");
    let noseg = LedgerIndex::open(&ledger_dir, &noseg_dir, public).unwrap();
    assert_equivalent(store.ledger(), &noseg, &["FieldmouseWorks/Conary"]);
    assert!(admin::verify(&noseg_dir, &ledger_dir, &public).ok);
}

#[test]
fn checkpoint_rebuild_matches_full_replay_row_for_row() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let mut store = setup_store(&ledger_dir);
    let r_a = repo("FieldmouseWorks/Alpha");
    let r_b = repo("FieldmouseWorks/Beta");

    let c1 = ChangeId::new().unwrap();
    let c2 = ChangeId::new().unwrap();
    let c3 = ChangeId::new().unwrap();
    let c4 = ChangeId::new().unwrap();
    let c5 = ChangeId::new().unwrap();
    let cand_a1 = CandidateId::new().unwrap();
    let cand_b1 = CandidateId::new().unwrap();
    let cand_a2 = CandidateId::new().unwrap();
    let cand_b2 = CandidateId::new().unwrap();
    let cand_a3 = CandidateId::new().unwrap();
    let rev1 = RevisionId::new(&commit("1"), &commit("2"));
    let rev2 = RevisionId::new(&commit("1"), &commit("3"));
    let rev3 = RevisionId::new(&commit("4"), &commit("5"));
    let rev4 = RevisionId::new(&commit("6"), &commit("7"));
    let rev5 = RevisionId::new(&commit("8"), &commit("9"));

    let sealed_bodies = vec![
        Body::Observe {
            change: c1,
            repo: r_a.clone(),
            pr: 1,
            author: actor("alice", Some("sess-1")),
        },
        Body::Intent {
            change: c1,
            summary: "alpha: initial".into(),
            body: "first body".into(),
            task: Some("FieldmouseWorks/Alpha#1".into()),
        },
        Body::Revision {
            change: c1,
            base: commit("1"),
            head: commit("2"),
        },
        Body::Classify {
            change: c1,
            revision: rev1,
            class: Class::R1,
            because: Some("touches core".into()),
            docs: true,
            policy: "pol1".into(),
            raised: vec!["review".into()],
        },
        Body::Evidence {
            change: c1,
            revision: rev1,
            kind: CheckKind::Ci,
            check: "cargo".into(),
            result: Outcome::Pass,
            source: "https://example.invalid/1".into(),
            attest: Some(Attest::Service {
                statement: "stmt".into(),
                key: "k".into(),
                signature: "s".into(),
            }),
        },
        Body::Degraded {
            change: c1,
            revision: rev1,
            what: Degraded::Record,
            why: "hiccup".into(),
        },
        Body::Restored {
            change: c1,
            revision: rev1,
            what: Degraded::Record,
        },
        Body::Observe {
            change: c2,
            repo: r_b.clone(),
            pr: 10,
            author: actor("bob", None),
        },
        Body::Intent {
            change: c2,
            summary: "beta: change".into(),
            body: "beta body".into(),
            task: None,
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
            raised: vec!["review".into()],
        },
        Body::Join {
            change: c2,
            revision: rev2,
            alone: false,
            raised: Vec::new(),
        },
        // Interleave candidates across r_a and r_b.
        Body::Candidate {
            candidate: cand_a1,
            repo: r_a.clone(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![Member {
                change: c1,
                revision: rev1,
            }],
            commit: commit("a"),
            tree: tree("d"),
            of: None,
        },
        Body::Candidate {
            candidate: cand_b1,
            repo: r_b.clone(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![Member {
                change: c2,
                revision: rev2,
            }],
            commit: commit("b"),
            tree: tree("e"),
            of: None,
        },
        Body::CandidateEvidence {
            candidate: cand_a1,
            kind: CheckKind::Ci,
            check: "gate".into(),
            result: Outcome::Fail,
            source: "https://example.invalid/gate".into(),
            attest: None,
        },
        Body::Verdict {
            candidate: cand_a1,
            verdict: Verdict::Red,
        },
        Body::Verdict {
            candidate: cand_b1,
            verdict: Verdict::Green,
        },
        Body::Release { candidate: cand_a1 },
        Body::Join {
            change: c1,
            revision: rev1,
            alone: true,
            raised: vec!["review".into()],
        },
        Body::Candidate {
            candidate: cand_a2,
            repo: r_a.clone(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![Member {
                change: c1,
                revision: rev1,
            }],
            commit: commit("c"),
            tree: tree("f"),
            of: None,
        },
        Body::Verdict {
            candidate: cand_a2,
            verdict: Verdict::Green,
        },
        Body::Land {
            change: c1,
            revision: rev1,
            before: commit("1"),
            after: commit("4"),
            by: Authority::Status {
                login: "steward".into(),
                id: Some(9),
            },
            landed_at: None,
        },
        Body::Finish {
            candidate: cand_a2,
            tree: tree("f"),
        },
        Body::LandedAt {
            change: c1,
            at: 9_000,
        },
        Body::Land {
            change: c2,
            revision: rev2,
            before: commit("1"),
            after: commit("5"),
            by: Authority::Status {
                login: "steward".into(),
                id: Some(9),
            },
            landed_at: Some(9_500),
        },
        Body::Outside {
            repo: r_a.clone(),
            before: Some(commit("4")),
            after: commit("6"),
        },
        Body::Observe {
            change: c3,
            repo: r_a.clone(),
            pr: 2,
            author: actor("carol", Some("sess-1")),
        },
        Body::Revision {
            change: c3,
            base: commit("4"),
            head: commit("5"),
        },
        Body::Undo {
            change: c3,
            reverts: vec![c1],
            asked: Asked::Change,
            reason: Some("revert alpha".into()),
        },
        Body::Land {
            change: c3,
            revision: rev3,
            before: commit("6"),
            after: commit("7"),
            by: Authority::Status {
                login: "steward".into(),
                id: Some(9),
            },
            landed_at: Some(10_000),
        },
        Body::Observe {
            change: c4,
            repo: r_b.clone(),
            pr: 11,
            author: actor("dave", None),
        },
        Body::Revision {
            change: c4,
            base: commit("6"),
            head: commit("7"),
        },
        Body::Close { change: c4 },
        Body::Reopen { change: c4 },
        Body::Join {
            change: c4,
            revision: rev4,
            alone: false,
            raised: Vec::new(),
        },
        Body::Candidate {
            candidate: cand_b2,
            repo: r_b.clone(),
            trunk: "main".into(),
            base: commit("6"),
            changes: vec![Member {
                change: c4,
                revision: rev4,
            }],
            commit: commit("8"),
            tree: tree("e"),
            of: None,
        },
        Body::Verdict {
            candidate: cand_b2,
            verdict: Verdict::Dropped,
        },
        Body::Leave {
            change: c4,
            why: Left::Unready,
            trunk: None,
        },
        Body::Close { change: c4 },
    ];
    for (i, body) in sealed_bodies.into_iter().enumerate() {
        store.record_at(body, 1_000 + i as i64 * 10).unwrap();
    }
    let public = key().verifying_key();
    let head1 = store.head().unwrap();
    log::save_anchor(store.writer().unwrap().lock(), Some(head1), "h1").unwrap();

    // Full replay index built BEFORE rotation (no checkpoint exists).
    let replay_at_head_dir = dir.path().join("replay-at-head");
    let _replay_at_head = LedgerIndex::open(&ledger_dir, &replay_at_head_dir, public).unwrap();

    // Rotate so checkpoint is at head with an empty active log.
    store.rotate().unwrap().unwrap();
    let ckpt_at_head_dir = dir.path().join("ckpt-at-head");
    let ckpt_at_head = LedgerIndex::open(&ledger_dir, &ckpt_at_head_dir, public).unwrap();
    assert_equivalent(
        store.ledger(),
        &ckpt_at_head,
        &["FieldmouseWorks/Alpha", "FieldmouseWorks/Beta"],
    );
    assert!(admin::verify(&ckpt_at_head_dir, &ledger_dir, &public).ok);
    {
        let left = Connection::open(replay_at_head_dir.join(DB)).unwrap();
        let right = Connection::open(ckpt_at_head_dir.join(DB)).unwrap();
        assert_state_tables_match(&left, &right, "checkpoint at head");
        let (base_seq, base_op, head_seq, head_op, ops_count): (i64, String, i64, String, i64) =
            right
                .query_row(
                    "SELECT base_seq, base_op_id, head_seq, head_op_id, (SELECT count(*) FROM ops)
                 FROM meta WHERE id = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .unwrap();
        assert_eq!(base_seq, head1.seq as i64);
        assert_eq!(head_seq, base_seq);
        assert_eq!(base_op, head1.op.to_string());
        assert_eq!(head_op, base_op);
        assert_eq!(ops_count, 0);
    }

    // Now append active ops after base and compare checkpoint-seeded cold rebuild
    // against an unrotated full-replay index built from the exact same ops.
    let active_bodies = vec![
        Body::Observe {
            change: c5,
            repo: r_a.clone(),
            pr: 3,
            author: actor("eve", Some("sess-2")),
        },
        Body::Intent {
            change: c5,
            summary: "alpha: post-checkpoint".into(),
            body: "written in active ops.jsonl".into(),
            task: None,
        },
        Body::Revision {
            change: c5,
            base: commit("8"),
            head: commit("9"),
        },
        Body::Join {
            change: c5,
            revision: rev5,
            alone: false,
            raised: Vec::new(),
        },
        Body::Candidate {
            candidate: cand_a3,
            repo: r_a.clone(),
            trunk: "main".into(),
            base: commit("8"),
            changes: vec![Member {
                change: c5,
                revision: rev5,
            }],
            commit: commit("0"),
            tree: tree("d"),
            of: None,
        },
        Body::Outside {
            repo: r_b.clone(),
            before: Some(commit("5")),
            after: commit("a"),
        },
    ];
    for (i, body) in active_bodies.into_iter().enumerate() {
        store.record_at(body, 5_000 + i as i64 * 10).unwrap();
    }
    let head2 = store.head().unwrap();
    log::save_anchor(store.writer().unwrap().lock(), Some(head2), "h2").unwrap();

    // Update the unrotated index incrementally from `replay_at_head`, wait:
    // rebuild it from a fresh unrotated ledger holding the same op log?
    // Even better: concatenate the decompressed segments + active ops.jsonl
    // into an unrotated directory to get a genuine full replay of ALL ops.
    let unrotated_dir = dir.path().join("unrotated-ledger");
    fs::create_dir_all(&unrotated_dir).unwrap();
    let mut full_log = Vec::new();
    let manifest = log::Manifest::load(&ledger_dir, &public).unwrap().unwrap();
    for seg in &manifest.segments {
        let mut dec =
            zstd::Decoder::new(fs::File::open(ledger_dir.join(&seg.file)).unwrap()).unwrap();
        dec.read_to_end(&mut full_log).unwrap();
    }
    full_log.extend_from_slice(&fs::read(log::log_path(&ledger_dir)).unwrap());
    fs::write(log::log_path(&unrotated_dir), &full_log).unwrap();
    fs::copy(
        log::anchor_path(&ledger_dir),
        log::anchor_path(&unrotated_dir),
    )
    .unwrap();

    let replay_after_dir = dir.path().join("replay-after");
    let _replay_after = LedgerIndex::open(&unrotated_dir, &replay_after_dir, public).unwrap();
    let ckpt_after_dir = dir.path().join("ckpt-after");
    let ckpt_after = LedgerIndex::open(&ledger_dir, &ckpt_after_dir, public).unwrap();
    assert_equivalent(
        store.ledger(),
        &ckpt_after,
        &["FieldmouseWorks/Alpha", "FieldmouseWorks/Beta"],
    );
    assert!(admin::verify(&ckpt_after_dir, &ledger_dir, &public).ok);
    {
        let left = Connection::open(replay_after_dir.join(DB)).unwrap();
        let right = Connection::open(ckpt_after_dir.join(DB)).unwrap();
        assert_state_tables_match(&left, &right, "checkpoint plus active ops");
        let ops_after: Vec<(i64, String, i64)> = right
            .prepare("SELECT seq, op_id, at FROM ops ORDER BY seq")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(ops_after.len(), 6);
        assert_eq!(ops_after[0].0, head1.seq as i64 + 1);
        assert_eq!(ops_after.last().unwrap().0, head2.seq as i64);
        assert_eq!(ops_after.last().unwrap().1, head2.op.to_string());
    }
}

#[test]
fn cold_rebuild_anchor_below_base_accepted_or_refused() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let mut store = setup_store(&ledger_dir);
    store.set_rotation(Rotation {
        max_bytes: u64::MAX,
        max_ops: 3,
    });
    for pr in 1..=8 {
        store
            .record(Body::Observe {
                change: ChangeId::new().unwrap(),
                repo: repo("o/r"),
                pr,
                author: actor("alice", None),
            })
            .unwrap();
    }
    let public = key().verifying_key();
    let manifest = log::Manifest::load(&ledger_dir, &public).unwrap().unwrap();
    let mut sealed_ops = Vec::new();
    log::active::sealed_after(&ledger_dir, &public, Some(&manifest), None, |seq, op| {
        sealed_ops.push(log::Anchor { seq, op: op.id });
        Ok::<(), LogError>(())
    })
    .unwrap();
    assert_eq!(sealed_ops.len(), 6);

    // Accepted: inside older segment, at older segment's boundary, at base.
    for a in [sealed_ops[1], sealed_ops[2], sealed_ops[5]] {
        fs::write(log::anchor_path(&ledger_dir), format!("{a} a1\n")).unwrap();
        let idx_dir = dir.path().join(format!("ok-{}", a.seq));
        let idx = LedgerIndex::open(&ledger_dir, &idx_dir, public).unwrap();
        assert_equivalent(store.ledger(), &idx, &["o/r"]);
        assert!(admin::verify(&idx_dir, &ledger_dir, &public).ok);
    }

    // Mismatched: wrong op id at seq below base and at base.
    for (at, wrong) in [(1, 0), (2, 1), (5, 4)] {
        let a = log::Anchor {
            seq: sealed_ops[at].seq,
            op: sealed_ops[wrong].op,
        };
        fs::write(log::anchor_path(&ledger_dir), format!("{a} bad\n")).unwrap();
        let err = LedgerIndex::open(&ledger_dir, &dir.path().join(format!("bad-{at}")), public)
            .err()
            .expect("mismatch must fail");
        assert!(
            matches!(err, IndexError::Log(LogError::Unanchored(_))),
            "expected Unanchored for {a}, got {err:?}"
        );
    }

    // Missing segment holding anchor strictly below base must refuse.
    fs::write(
        log::anchor_path(&ledger_dir),
        format!("{} a1\n", sealed_ops[1]),
    )
    .unwrap();
    for entry in fs::read_dir(ledger_dir.join("segments")).unwrap() {
        fs::remove_file(entry.unwrap().path()).unwrap();
    }
    let err = LedgerIndex::open(&ledger_dir, &dir.path().join("missing-seg"), public)
        .err()
        .expect("missing segment for anchor below base must fail");
    assert!(
        matches!(err, IndexError::Log(LogError::Io(_))),
        "expected Io error for missing segment, got {err:?}"
    );
}

#[test]
fn corrupt_or_missing_checkpoint_refused_and_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let mut store = setup_store(&ledger_dir);
    for pr in 1..=4 {
        store
            .record(Body::Observe {
                change: ChangeId::new().unwrap(),
                repo: repo("o/r"),
                pr,
                author: actor("alice", None),
            })
            .unwrap();
    }
    store.rotate().unwrap().unwrap();
    let public = key().verifying_key();
    let manifest = log::Manifest::load(&ledger_dir, &public).unwrap().unwrap();
    let sealed = manifest.checkpoints.last().unwrap().clone();
    let ckpt_path = ledger_dir.join(&sealed.file);
    let orig_bytes = fs::read(&ckpt_path).unwrap();
    let (header_line, state_line) = read_checkpoint_parts(&ledger_dir, &sealed);
    let orig_manifest = fs::read(log::manifest_path(&ledger_dir)).unwrap();

    // Build a valid index, then flip `log_whole = 0` and change the manifest
    // stamp (touching an active log) so `sync_existing_locked` forces
    // `rebuild_full` -> `clear_tables(&tx)` -> `seed_from_checkpoint` -> rollback.
    let index_dir = dir.path().join("existing");
    let index = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    let before_rows = query_rows(
        &Connection::open(index_dir.join(DB)).unwrap(),
        "SELECT id, pr FROM changes ORDER BY seq_order",
    );
    assert_eq!(before_rows.len(), 4);
    let force_rebuild_on_refresh = || {
        let conn = Connection::open(index_dir.join(DB)).unwrap();
        conn.execute(
            "UPDATE meta SET log_whole = 0, log_len = 9999, manifest_ino = NULL",
            [],
        )
        .unwrap();
    };

    let restore = || {
        fs::write(&ckpt_path, &orig_bytes).unwrap();
        fs::write(log::manifest_path(&ledger_dir), &orig_manifest).unwrap();
    };

    // 1. Missing checkpoint file.
    fs::remove_file(&ckpt_path).unwrap();
    let cold = LedgerIndex::open(&ledger_dir, &dir.path().join("cold-missing"), public);
    assert!(matches!(cold, Err(IndexError::Log(LogError::Io(_)))));
    force_rebuild_on_refresh();
    let err = index.refresh().unwrap_err();
    assert!(matches!(err, IndexError::Log(LogError::Io(_))));
    assert_eq!(
        query_rows(
            &Connection::open(index_dir.join(DB)).unwrap(),
            "SELECT id, pr FROM changes ORDER BY seq_order",
        ),
        before_rows,
        "rollback must preserve previous rows on missing checkpoint"
    );
    restore();

    // 2. Flipped byte in the compressed checkpoint file.
    let mut flipped = orig_bytes.clone();
    let mid = flipped.len() / 2;
    flipped[mid] ^= 0x01;
    fs::write(&ckpt_path, &flipped).unwrap();
    let cold = LedgerIndex::open(&ledger_dir, &dir.path().join("cold-flipped"), public);
    assert!(matches!(cold, Err(IndexError::Log(_))));
    force_rebuild_on_refresh();
    assert!(matches!(index.refresh(), Err(IndexError::Log(_))));
    assert_eq!(
        query_rows(
            &Connection::open(index_dir.join(DB)).unwrap(),
            "SELECT id, pr FROM changes ORDER BY seq_order",
        ),
        before_rows,
        "rollback must preserve previous rows on flipped byte"
    );
    restore();

    // 3. Valid JSON with wrong hash (unsigned modification).
    let mut state_val: Value = serde_json::from_str(&state_line).unwrap();
    state_val["seen"].as_array_mut().unwrap().reverse();
    let wrong_state = serde_json::to_string(&state_val).unwrap();
    write_zstd(&ckpt_path, &format!("{header_line}\n{wrong_state}\n"));
    let err = LedgerIndex::open(&ledger_dir, &dir.path().join("cold-wrong-hash"), public)
        .err()
        .expect("wrong hash must fail");
    assert!(
        matches!(&err, IndexError::Log(LogError::Sealed { reason, .. }) if reason.contains("doesn't hash as signed")),
        "expected hash mismatch, got {err:?}"
    );
    force_rebuild_on_refresh();
    let err = index.refresh().unwrap_err();
    assert!(
        matches!(&err, IndexError::Log(LogError::Sealed { reason, .. }) if reason.contains("doesn't hash as signed")),
        "expected hash mismatch on refresh, got {err:?}"
    );
    assert_eq!(
        query_rows(
            &Connection::open(index_dir.join(DB)).unwrap(),
            "SELECT id, pr FROM changes ORDER BY seq_order",
        ),
        before_rows,
        "rollback must preserve previous rows on wrong hash"
    );
    restore();

    // 4. Trailing garbage after valid JSON (unsigned -> reports hash mismatch).
    write_zstd(
        &ckpt_path,
        &format!("{header_line}\n{state_line} {{garbage}}\n"),
    );
    let err = LedgerIndex::open(&ledger_dir, &dir.path().join("cold-garbage"), public)
        .err()
        .expect("trailing garbage must fail");
    assert!(
        matches!(&err, IndexError::Log(LogError::Sealed { reason, .. }) if reason.contains("doesn't hash as signed")),
        "expected hash mismatch on trailing garbage, got {err:?}"
    );
    force_rebuild_on_refresh();
    assert!(matches!(
        index.refresh(),
        Err(IndexError::Log(LogError::Sealed { .. }))
    ));
    assert_eq!(
        query_rows(
            &Connection::open(index_dir.join(DB)).unwrap(),
            "SELECT id, pr FROM changes ORDER BY seq_order",
        ),
        before_rows,
        "rollback must preserve previous rows on trailing garbage"
    );
    restore();

    // 5. Signed state-level invalid cases (hash holds, validation rejects).
    // 5a. Signed trailing garbage caught by `de.end()`.
    replace_signed_checkpoint(&ledger_dir, &format!("{state_line} true"));
    let err = LedgerIndex::open(&ledger_dir, &dir.path().join("cold-signed-tail"), public)
        .err()
        .expect("signed trailing token must fail");
    assert!(matches!(err, IndexError::Log(LogError::Sealed { .. })));
    restore();

    // 5b. Wrong `head`.
    let mut bad_head: Value = serde_json::from_str(&state_line).unwrap();
    bad_head["head"] = Value::Null;
    replace_signed_checkpoint(&ledger_dir, &serde_json::to_string(&bad_head).unwrap());
    let err = LedgerIndex::open(&ledger_dir, &dir.path().join("cold-bad-head"), public)
        .err()
        .expect("head mismatch must fail");
    assert!(matches!(err, IndexError::Log(LogError::Sealed { .. })));
    restore();

    // 5c. Duplicate `seen`.
    let mut dup_seen: Value = serde_json::from_str(&state_line).unwrap();
    let first = dup_seen["seen"][0].clone();
    dup_seen["seen"].as_array_mut().unwrap().push(first);
    replace_signed_checkpoint(&ledger_dir, &serde_json::to_string(&dup_seen).unwrap());
    let err = LedgerIndex::open(&ledger_dir, &dir.path().join("cold-dup-seen"), public)
        .err()
        .expect("duplicate seen must fail");
    assert!(matches!(err, IndexError::Log(LogError::Sealed { .. })));
    restore();

    // 5d. Missing field (`by_pr`).
    let mut missing: Value = serde_json::from_str(&state_line).unwrap();
    missing.as_object_mut().unwrap().remove("by_pr");
    replace_signed_checkpoint(&ledger_dir, &serde_json::to_string(&missing).unwrap());
    let err = LedgerIndex::open(&ledger_dir, &dir.path().join("cold-missing-field"), public)
        .err()
        .expect("missing field must fail");
    assert!(matches!(err, IndexError::Log(LogError::Sealed { .. })));
    restore();

    // After restoring, the existing index refreshes cleanly again (note: restore
    // leaves `log_whole = 0` from test 4, so refresh rebuilds cleanly).
    let before = rebuilds();
    index.refresh().unwrap();
    assert_eq!(rebuilds(), before + 1);
    assert_equivalent(store.ledger(), &index, &["o/r"]);
}

#[test]
fn schema_version_mismatch_rebuilds_from_checkpoint_without_reading_segments() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let mut store = setup_store(&ledger_dir);
    store.set_rotation(Rotation {
        max_bytes: u64::MAX,
        max_ops: 6,
    });
    let r = repo("FieldmouseWorks/Conary");
    let c1 = ChangeId::new().unwrap();
    let c2 = ChangeId::new().unwrap();
    store
        .record(Body::Observe {
            change: c1,
            repo: r.clone(),
            pr: 1,
            author: actor("alice", None),
        })
        .unwrap();
    store
        .record(Body::Observe {
            change: c2,
            repo: r.clone(),
            pr: 2,
            author: actor("bob", None),
        })
        .unwrap();
    for round in 0..48u64 {
        let change = if round % 2 == 0 { c1 } else { c2 };
        store
            .record(Body::Intent {
                change,
                summary: format!("v2 round {round}"),
                body: incompressible(100 + round, 2048),
                task: None,
            })
            .unwrap();
    }
    let public = key().verifying_key();
    let manifest = log::Manifest::load(&ledger_dir, &public).unwrap().unwrap();
    assert!(manifest.segments.len() >= 2);
    let sealed_bytes = dir_files_bytes(&ledger_dir.join("segments"));
    let base = manifest.base().unwrap();
    log::save_anchor(store.writer().unwrap().lock(), Some(base), "base").unwrap();

    let index_dir = dir.path().join("index");
    let idx = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    drop(idx);

    // Force schema downgrade so `LedgerIndex::open` must rebuild.
    {
        let conn = Connection::open(index_dir.join(DB)).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION - 1)
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    let before = thread_rchar();
    let before_rebuilds = rebuilds();
    let reopened = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    assert_eq!(rebuilds(), before_rebuilds + 1);
    #[cfg(target_os = "linux")]
    {
        let read = thread_rchar() - before;
        assert!(
            read < sealed_bytes,
            "schema-mismatch rebuild read {read} bytes, expected < sealed_bytes ({sealed_bytes})"
        );
    }
    assert_eq!(
        admin::status(&index_dir, &ledger_dir, &public).user_version,
        Some(SCHEMA_VERSION)
    );
    assert_equivalent(store.ledger(), &reopened, &["FieldmouseWorks/Conary"]);
    assert!(admin::verify(&index_dir, &ledger_dir, &public).ok);
}
