//! Tests for index directory ownership/symlink hardening and cross-thread
//! flock serialization across `open`, `rebuild_at`, and `clear`.

use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;

use crate::id::{CandidateId, ChangeId, RevisionId};
use crate::log;
use crate::op::{Body, Member};

use super::super::{
    DB, IndexError, IndexLock, LOCK, LedgerIndex, SearchFilter, TAG, can_use_local_index,
    check_index_dir_metadata, clear, is_owned_local_index_dir,
};
use super::{actor, assert_equivalent, commit, key, repo, setup_store, tree};

#[test]
fn local_index_and_prepare_dir_reject_symlinks_and_foreign_owners() {
    let euid = rustix::process::geteuid().as_raw();
    let other_uid = euid.wrapping_add(1);

    // 1. Pure ownership / symlink / mode validation logic.
    assert!(is_owned_local_index_dir(false, true, euid, euid));
    assert!(!is_owned_local_index_dir(true, true, euid, euid));
    assert!(!is_owned_local_index_dir(false, false, euid, euid));
    assert!(!is_owned_local_index_dir(false, true, other_uid, euid));

    let p = Path::new("/tmp/index");
    assert_eq!(
        check_index_dir_metadata(p, true, true, euid, 0o700, euid, false)
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        check_index_dir_metadata(p, false, false, euid, 0o700, euid, false)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    // Foreign UID must be rejected even if group/world-writable.
    assert_eq!(
        check_index_dir_metadata(p, false, true, other_uid, 0o770, euid, false)
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        check_index_dir_metadata(p, false, true, other_uid, 0o777, euid, false)
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    // Same-UID group-writable dedicated dir requests chmod to 0700; 0700 and ledger root do not.
    assert!(check_index_dir_metadata(p, false, true, euid, 0o770, euid, false).unwrap());
    assert!(!check_index_dir_metadata(p, false, true, euid, 0o700, euid, false).unwrap());
    assert!(!check_index_dir_metadata(p, false, true, euid, 0o755, euid, true).unwrap());

    // 2. Filesystem symlink rejection on both default local-index check and explicit open.
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let _store = setup_store(&ledger_dir);
    let public = key().verifying_key();

    let target = dir.path().join("target-dir");
    fs::create_dir_all(&target).unwrap();
    let local_link = ledger_dir.join("index");
    symlink(&target, &local_link).unwrap();

    assert!(
        !can_use_local_index(&ledger_dir, &local_link, euid),
        "symlinked <ledger>/index must not be accepted as local index"
    );

    let err = LedgerIndex::open(&ledger_dir, &local_link, public)
        .err()
        .expect("opening a symlinked index_dir must fail");
    assert!(
        matches!(err, IndexError::Io(ref e) if e.kind() == io::ErrorKind::PermissionDenied),
        "expected PermissionDenied for symlinked index_dir, got {err:?}"
    );
    assert!(!target.join(DB).exists());

    // 3. Same-UID group-writable dedicated index dir is tightened to 0700 on open.
    let loose_dir = dir.path().join("loose-index");
    fs::create_dir_all(&loose_dir).unwrap();
    fs::set_permissions(&loose_dir, Permissions::from_mode(0o770)).unwrap();
    let _idx = LedgerIndex::open(&ledger_dir, &loose_dir, public).unwrap();
    let mode = fs::symlink_metadata(&loose_dir)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o700,
        "dedicated index dir should be tightened to 0700"
    );

    // 4. Symlinked lockfile is rejected via O_NOFOLLOW.
    let symlink_lock_dir = dir.path().join("symlink-lock-dir");
    fs::create_dir_all(&symlink_lock_dir).unwrap();
    let decoy = dir.path().join("decoy-lock");
    fs::write(&decoy, b"decoy").unwrap();
    symlink(&decoy, symlink_lock_dir.join(LOCK)).unwrap();
    assert!(
        IndexLock::acquire(&symlink_lock_dir).is_err(),
        "IndexLock::acquire must refuse a symlinked lockfile"
    );
}

#[test]
fn concurrent_first_time_open_rebuild_and_clear_serialize_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let mut store = setup_store(&ledger_dir);
    let r = repo("o/r");

    let mut expected_ops = 0u64;
    for pr in 1..=6u64 {
        let c = ChangeId::new().unwrap();
        let rev = RevisionId::new(&commit("1"), &format!("{pr:040x}").parse().unwrap());
        let cand = CandidateId::new().unwrap();
        for (j, body) in [
            Body::Observe {
                change: c,
                repo: r.clone(),
                pr,
                author: actor("alice", Some("sess-1")),
            },
            Body::Intent {
                change: c,
                summary: format!("change {pr}: concurrent index serialization"),
                body: "verifies flock serialization".into(),
                task: None,
            },
            Body::Revision {
                change: c,
                base: commit("1"),
                head: format!("{pr:040x}").parse().unwrap(),
            },
            Body::Join {
                change: c,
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
                    change: c,
                    revision: rev,
                }],
                commit: format!("{:040x}", 100 + pr).parse().unwrap(),
                tree: tree("f"),
                of: None,
            },
            Body::Verdict {
                candidate: cand,
                verdict: crate::op::Verdict::Red,
            },
        ]
        .into_iter()
        .enumerate()
        {
            store.record_at(body, (pr as i64) * 100 + j as i64).unwrap();
            expected_ops += 1;
        }
    }
    let head = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head, "a1").unwrap();
    let public = key().verifying_key();

    // 1. 8 threads simultaneously opening an absent index dir must serialize
    //    cleanly: zero errors, identical query results, and only ONE thread
    //    parses `ops.jsonl` while the other 7 reuse the freshly built DB.
    let workers = 8;
    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let b = Arc::clone(&barrier);
        let ld = ledger_dir.clone();
        let id = index_dir.clone();
        handles.push(thread::spawn(move || {
            b.wait();
            let before = log::lines_read();
            let idx = LedgerIndex::open(&ld, &id, public).unwrap();
            let read = log::lines_read() - before;
            let count = idx.list(None, None, None, None).unwrap().len();
            let hits = idx
                .search("serialization", &SearchFilter::default())
                .unwrap()
                .len();
            (read, count, hits)
        }));
    }

    let mut total_lines_read = 0u64;
    for h in handles {
        let (read, count, hits) = h.join().unwrap();
        assert_eq!(count, 6);
        assert_eq!(hits, 6);
        total_lines_read += read;
    }
    assert_eq!(
        total_lines_read, expected_ops,
        "expected exactly one first-time rebuild pass across {workers} concurrent openers"
    );
    assert!(index_dir.join(TAG).is_file());
    let lock_mode = fs::symlink_metadata(index_dir.join(LOCK))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(lock_mode, 0o600);

    // 2. Concurrent `open`, `rebuild_at`, and `clear` serialize with zero errors.
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::with_capacity(8);
    for i in 0..8 {
        let b = Arc::clone(&barrier);
        let ld = ledger_dir.clone();
        let id = index_dir.clone();
        handles.push(thread::spawn(move || {
            b.wait();
            match i {
                0..=3 => {
                    let idx = LedgerIndex::open(&ld, &id, public).unwrap();
                    let count = idx.list(None, None, None, None).unwrap().len();
                    assert_eq!(count, 6);
                }
                4 | 5 => {
                    let st = LedgerIndex::rebuild_at(&ld, &id, public).unwrap();
                    assert_eq!(st.changes, Some(6));
                }
                _ => {
                    clear(&id).unwrap();
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let final_idx = LedgerIndex::open(&ledger_dir, &index_dir, public).unwrap();
    assert_equivalent(store.ledger(), &final_idx, &["o/r"], &[&"f".repeat(40)]);
}
