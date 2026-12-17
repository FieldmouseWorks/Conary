//! Verifies that Conary's exported ledger layout (`layout`) covers every
//! top-level file and directory produced by `log`, `LedgerIndex`, and `Cache`
//! (including legacy store retirement).
use conary_core::Store;
use conary_core::id::ChangeId;
use conary_core::index::{self, LedgerIndex};
use conary_core::log::{self, Lock};
use conary_core::op::{Actor, ActorKind, Body};
use conary_flow::cache::Cache;
use conary_flow::layout::{self, EntryKind};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn log_index_cache_and_train_match_exported_layout() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // Pre-populate legacy cache entries and verify classify covers them before retirement.
    for legacy_dir in [layout::LEGACY_ETAGS_DIR, layout::LEGACY_FLOW_ETAGS_DIR] {
        assert_eq!(layout::classify(legacy_dir), Some(EntryKind::PrivateDir));
        let path = root.join(legacy_dir);
        fs::create_dir(&path).unwrap();
        fs::write(
            path.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
    }
    assert_eq!(
        layout::classify(layout::LEGACY_MERGE_BASES_FILE),
        Some(EntryKind::WritableFile)
    );
    fs::write(root.join(layout::LEGACY_MERGE_BASES_FILE), "").unwrap();

    let key_path = log::key_path(root);
    let key = log::load_or_create_key(&key_path).unwrap();
    let lock = Lock::take(root).unwrap();
    log::save_anchor(&lock, None, "c0").unwrap();
    drop(lock);

    let mut store = Store::open(Lock::take(root).unwrap(), key.clone(), None).unwrap();
    store
        .record_at(
            Body::Observe {
                change: ChangeId::new().unwrap(),
                repo: "o/r".parse().unwrap(),
                pr: 1,
                author: Actor {
                    kind: ActorKind::Person,
                    login: "someone".into(),
                    id: None,
                    session: None,
                },
            },
            1000,
        )
        .unwrap();
    assert!(store.rotate().unwrap().is_some());
    store
        .record_at(
            Body::Observe {
                change: ChangeId::new().unwrap(),
                repo: "o/r".parse().unwrap(),
                pr: 2,
                author: Actor {
                    kind: ActorKind::Person,
                    login: "someone".into(),
                    id: None,
                    session: None,
                },
            },
            1001,
        )
        .unwrap();

    drop(store);

    // Ensure `<ledger>/train/` classification remains covered by declared layout.
    assert_eq!(
        layout::classify(layout::TRAIN_DIR),
        Some(EntryKind::WritableDir)
    );
    fs::create_dir(root.join(layout::TRAIN_DIR)).unwrap();

    // Reopen to leave verified mark, open LedgerIndex, and open Cache (retiring legacy files).
    let _store = Store::open(Lock::take(root).unwrap(), key.clone(), None).unwrap();
    let index_dir = index::resolve_dir(None, root);
    let _index = LedgerIndex::open(root, &index_dir, key.verifying_key()).unwrap();
    let _cache = Cache::open_for(None, root).unwrap();

    let mut entries = BTreeSet::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let kind = layout::classify(&name)
            .unwrap_or_else(|| panic!("unexpected entry in ledger root: {name}"));
        let meta = fs::symlink_metadata(entry.path()).unwrap();
        match kind {
            EntryKind::WritableDir => {
                assert!(meta.is_dir(), "{name} should be a dir");
                assert_ne!(
                    meta.permissions().mode() & 0o077,
                    0,
                    "{name} must not be private"
                );
            }
            EntryKind::PrivateDir => {
                assert!(meta.is_dir(), "{name} should be a dir");
                assert_eq!(meta.permissions().mode() & 0o777, 0o700, "{name}");
            }
            EntryKind::SecretKey | EntryKind::WritableFile | EntryKind::ReplacedFile => {
                assert!(meta.is_file(), "{name} should be a file");
            }
        }
        entries.insert(name);
    }

    for expected in [
        layout::KEY_FILE,
        layout::PUBLIC_KEY_FILE,
        layout::LOCK_FILE,
        layout::LOG_FILE,
        layout::ANCHOR_FILE,
        layout::VERIFIED_FILE,
        layout::MANIFEST_FILE,
        layout::TRAIN_DIR,
        layout::SEGMENTS_DIR,
        layout::CHECKPOINTS_DIR,
        layout::CACHE_DIR,
        layout::INDEX_DIR,
    ] {
        assert!(entries.contains(expected), "missing {expected}");
    }
    for retired in [
        layout::LEGACY_ETAGS_DIR,
        layout::LEGACY_FLOW_ETAGS_DIR,
        layout::LEGACY_MERGE_BASES_FILE,
    ] {
        assert!(!entries.contains(retired), "{retired} should be retired");
    }
}
