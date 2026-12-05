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

#[test]
fn preplanted_symlink_hardlink_loose_db_and_sidecars_are_rejected_and_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let mut store = setup_store(&ledger_dir);
    let r = repo("o/r");
    let c1 = ChangeId::new().unwrap();
    store
        .record_at(
            Body::Observe {
                change: c1,
                repo: r.clone(),
                pr: 42,
                author: actor("alice", Some("sess-1")),
            },
            1_000,
        )
        .unwrap();
    let head = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head, "a1").unwrap();
    let public = key().verifying_key();

    // Build a legitimate DB in another directory, then tamper with its PR value
    // so it still matches the verifying key, schema, and `ops.jsonl` stamp!
    let decoy_dir = dir.path().join("decoy-index");
    let _decoy = LedgerIndex::open(&ledger_dir, &decoy_dir, public).unwrap();
    drop(_decoy);
    let decoy_db = decoy_dir.join(DB);
    {
        let conn = rusqlite::Connection::open(&decoy_db).unwrap();
        conn.execute("UPDATE changes SET pr = 9999", []).unwrap();
    }
    let decoy_bytes_before = fs::read(&decoy_db).unwrap();

    // 1. Preplanted symlink at `ledger-index.db` pointing to the matching decoy DB:
    //    must NOT be trusted, must be unlinked without modifying the decoy target,
    //    and rebuilt cleanly from `ops.jsonl` (PR 42, not 9999) with 0600 mode.
    let sym_dir = dir.path().join("sym-index");
    fs::create_dir_all(&sym_dir).unwrap();
    symlink(&decoy_db, sym_dir.join(DB)).unwrap();
    assert_eq!(
        super::super::status(&sym_dir, &ledger_dir, &public).freshness,
        super::super::Freshness::Corrupt
    );
    assert!(!super::super::verify(&sym_dir, &ledger_dir, &public).ok);

    let idx_sym = LedgerIndex::open(&ledger_dir, &sym_dir, public).unwrap();
    assert_eq!(idx_sym.change(c1).unwrap().unwrap().pr, 42);
    let sym_meta = fs::symlink_metadata(sym_dir.join(DB)).unwrap();
    assert!(!sym_meta.file_type().is_symlink());
    assert_eq!(sym_meta.permissions().mode() & 0o777, 0o600);
    // Symlink target was never modified!
    assert_eq!(fs::read(&decoy_db).unwrap(), decoy_bytes_before);

    // 2. Hardlinked (`nlink > 1`) `ledger-index.db`: rejected and rebuilt cleanly.
    let hl_dir = dir.path().join("hardlink-index");
    fs::create_dir_all(&hl_dir).unwrap();
    fs::hard_link(&decoy_db, hl_dir.join(DB)).unwrap();
    let idx_hl = LedgerIndex::open(&ledger_dir, &hl_dir, public).unwrap();
    assert_eq!(idx_hl.change(c1).unwrap().unwrap().pr, 42);
    let hl_meta = fs::symlink_metadata(hl_dir.join(DB)).unwrap();
    assert_eq!(hl_meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read(&decoy_db).unwrap(), decoy_bytes_before);

    // 3. Group-writable (`0660`) `ledger-index.db`: rejected and rebuilt with 0600.
    let loose_dir = dir.path().join("loose-db-index");
    fs::create_dir_all(&loose_dir).unwrap();
    fs::copy(&decoy_db, loose_dir.join(DB)).unwrap();
    fs::set_permissions(loose_dir.join(DB), Permissions::from_mode(0o660)).unwrap();
    let idx_loose = LedgerIndex::open(&ledger_dir, &loose_dir, public).unwrap();
    assert_eq!(idx_loose.change(c1).unwrap().unwrap().pr, 42);
    let loose_meta = fs::symlink_metadata(loose_dir.join(DB)).unwrap();
    assert_eq!(loose_meta.permissions().mode() & 0o777, 0o600);

    // 4. Symlinked `-wal` and `-shm` sidecars and symlinked `CACHEDIR.TAG`:
    //    all rejected, unlinked without modifying targets, and rebuilt cleanly.
    let sidecar_dir = dir.path().join("sidecar-index");
    let _orig = LedgerIndex::open(&ledger_dir, &sidecar_dir, public).unwrap();
    drop(_orig);
    let wal_target = dir.path().join("wal-target");
    let shm_target = dir.path().join("shm-target");
    let tag_target = dir.path().join("tag-target");
    fs::write(&wal_target, b"wal-sentinel").unwrap();
    fs::write(&shm_target, b"shm-sentinel").unwrap();
    fs::write(&tag_target, b"tag-sentinel").unwrap();

    let mut wal_name = sidecar_dir.join(DB).as_os_str().to_owned();
    wal_name.push("-wal");
    let wal_path = std::path::PathBuf::from(wal_name);
    let _ = fs::remove_file(&wal_path);
    symlink(&wal_target, &wal_path).unwrap();

    let mut shm_name = sidecar_dir.join(DB).as_os_str().to_owned();
    shm_name.push("-shm");
    let shm_path = std::path::PathBuf::from(shm_name);
    let _ = fs::remove_file(&shm_path);
    symlink(&shm_target, &shm_path).unwrap();

    fs::remove_file(sidecar_dir.join(TAG)).unwrap();
    symlink(&tag_target, sidecar_dir.join(TAG)).unwrap();

    let idx_sc = LedgerIndex::open(&ledger_dir, &sidecar_dir, public).unwrap();
    assert_eq!(idx_sc.change(c1).unwrap().unwrap().pr, 42);
    assert!(
        !fs::symlink_metadata(sidecar_dir.join(TAG))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::symlink_metadata(sidecar_dir.join(TAG))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(fs::read(&wal_target).unwrap(), b"wal-sentinel");
    assert_eq!(fs::read(&shm_target).unwrap(), b"shm-sentinel");
    assert_eq!(fs::read(&tag_target).unwrap(), b"tag-sentinel");
}

#[test]
fn preplanted_fifo_lockfile_is_rejected_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let index_dir = dir.path().join("fifo-index");
    let _store = setup_store(&ledger_dir);
    let public = key().verifying_key();

    fs::create_dir_all(&index_dir).unwrap();
    let lock_path = index_dir.join(LOCK);
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &lock_path,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        0,
    )
    .unwrap();

    // 1. Readerless FIFO: O_WRONLY | O_NONBLOCK fails immediately with ENXIO (no hang).
    let open_err = LedgerIndex::open(&ledger_dir, &index_dir, public)
        .err()
        .expect("LedgerIndex::open must fail on preplanted FIFO lockfile");
    assert!(matches!(open_err, IndexError::Io(_)), "got {open_err:?}");

    let clear_err = clear(&index_dir).expect_err("clear must fail on preplanted FIFO lockfile");
    assert!(matches!(clear_err, IndexError::Io(_)), "got {clear_err:?}");

    // 2. FIFO with an open reader: open succeeds nonblocking, then fstat rejects
    //    the non-regular file immediately with PermissionDenied.
    let reader_fd = rustix::fs::open(
        &lock_path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    let _reader = fs::File::from(reader_fd);

    let open_err = LedgerIndex::open(&ledger_dir, &index_dir, public)
        .err()
        .expect("LedgerIndex::open must reject FIFO lockfile even with an active reader");
    assert!(
        matches!(open_err, IndexError::Io(ref e) if e.kind() == io::ErrorKind::PermissionDenied),
        "expected PermissionDenied, got {open_err:?}"
    );
    let clear_err =
        clear(&index_dir).expect_err("clear must reject FIFO lockfile even with an active reader");
    assert!(
        matches!(clear_err, IndexError::Io(ref e) if e.kind() == io::ErrorKind::PermissionDenied),
        "expected PermissionDenied, got {clear_err:?}"
    );
}
