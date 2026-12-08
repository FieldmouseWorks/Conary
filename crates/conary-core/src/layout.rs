//! Authoritative on-disk layout of Conary's ledger directory.
//!
//! Every top-level file and directory that `conary-core` or `conary-flow`
//! creates or retires in the ledger root is declared here once so host access
//! renderers (such as POSIX ACL setup for a separate flow controller) never
//! drift from the filenames Conary actually opens.

/// The ledger's ed25519 signing key (`0600`, read-only to a separate controller).
pub const KEY_FILE: &str = "key";
/// The hex-encoded verifying key, replaced atomically via rename.
pub const PUBLIC_KEY_FILE: &str = "key.pub";
/// Advisory writer lock opened in place.
pub const LOCK_FILE: &str = "lock";
/// Active append-only op log opened in place.
pub const LOG_FILE: &str = "ops.jsonl";
/// Checked anchor copy opened/written by writers.
pub const ANCHOR_FILE: &str = "anchor";
/// Verified-prefix signature mark, replaced atomically via rename.
pub const VERIFIED_FILE: &str = "verified";
/// Sealed segment/checkpoint manifest, replaced atomically via rename.
pub const MANIFEST_FILE: &str = "manifest.json";
/// Legacy merge-bases cache file (retired into `cache/cache.db`).
pub const LEGACY_MERGE_BASES_FILE: &str = "merge-bases";

/// Shared per-repository merge-train locks directory.
pub const TRAIN_DIR: &str = "train";
/// Shared sealed op-log segments directory.
pub const SEGMENTS_DIR: &str = "segments";
/// Shared signed ledger checkpoints directory.
pub const CHECKPOINTS_DIR: &str = "checkpoints";

/// Per-consumer rebuildable ETag/merge-base cache directory (`0700`).
pub const CACHE_DIR: &str = "cache";
/// Per-consumer rebuildable SQLite WAL ledger index directory (`0700`).
pub const INDEX_DIR: &str = "index";
/// Legacy per-answer ledger ETag directory (`0700`, retired into `cache/cache.db`).
pub const LEGACY_ETAGS_DIR: &str = "etags";
/// Legacy per-answer flow ETag directory (`0700`, retired into `cache/cache.db`).
pub const LEGACY_FLOW_ETAGS_DIR: &str = "flow-etags";

/// Top-level regular files that writers open or modify in place.
pub const WRITABLE_FILES: &[&str] = &[LOCK_FILE, LOG_FILE, ANCHOR_FILE, LEGACY_MERGE_BASES_FILE];

/// Top-level regular files staged beside their target and renamed into place.
pub const REPLACED_FILES: &[&str] = &[PUBLIC_KEY_FILE, VERIFIED_FILE, MANIFEST_FILE];

/// Top-level directories shared across ledger writers.
pub const WRITABLE_DIRS: &[&str] = &[TRAIN_DIR, SEGMENTS_DIR, CHECKPOINTS_DIR];

/// Top-level subdirectories private (`0700`) to a single Unix user.
pub const PRIVATE_DIRS: &[&str] = &[
    CACHE_DIR,
    INDEX_DIR,
    LEGACY_ETAGS_DIR,
    LEGACY_FLOW_ETAGS_DIR,
];

/// Role of a top-level entry in the ledger directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    SecretKey,
    WritableFile,
    ReplacedFile,
    WritableDir,
    PrivateDir,
}

/// Classifies a top-level ledger entry name, or returns `None` for entries
/// outside Conary's declared layout.
pub fn classify(name: &str) -> Option<EntryKind> {
    if name == KEY_FILE {
        Some(EntryKind::SecretKey)
    } else if WRITABLE_FILES.contains(&name) {
        Some(EntryKind::WritableFile)
    } else if REPLACED_FILES.contains(&name) {
        Some(EntryKind::ReplacedFile)
    } else if WRITABLE_DIRS.contains(&name) {
        Some(EntryKind::WritableDir)
    } else if PRIVATE_DIRS.contains(&name) {
        Some(EntryKind::PrivateDir)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use crate::id::ChangeId;
    use crate::index::{self, LedgerIndex};
    use crate::log::{self, Lock, Rotation};
    use crate::op::{Actor, ActorKind, Body};
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn observe(pr: u64) -> Body {
        Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: "o/r".parse().unwrap(),
            pr,
            author: Actor {
                kind: ActorKind::Person,
                login: "someone".into(),
                id: None,
                session: None,
            },
        }
    }

    #[test]
    fn layout_entries_are_disjoint_and_classify_consistently() {
        let mut seen = BTreeSet::new();
        for (name, kind) in std::iter::once((KEY_FILE, EntryKind::SecretKey))
            .chain(WRITABLE_FILES.iter().map(|n| (*n, EntryKind::WritableFile)))
            .chain(REPLACED_FILES.iter().map(|n| (*n, EntryKind::ReplacedFile)))
            .chain(WRITABLE_DIRS.iter().map(|n| (*n, EntryKind::WritableDir)))
            .chain(PRIVATE_DIRS.iter().map(|n| (*n, EntryKind::PrivateDir)))
        {
            assert!(seen.insert(name), "duplicate layout entry: {name}");
            assert_eq!(classify(name), Some(kind), "{name}");
        }
        assert_eq!(classify("unknown"), None);
    }

    #[test]
    fn log_rotation_and_index_match_declared_layout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let key_path = log::key_path(root);
        let key = log::load_or_create_key(&key_path).unwrap();
        let lock = Lock::take(root).unwrap();
        log::save_anchor(&lock, None, "c0").unwrap();
        drop(lock);

        let mut store = Store::open(Lock::take(root).unwrap(), key.clone(), None).unwrap();
        store.set_rotation(Rotation {
            max_bytes: u64::MAX,
            max_ops: 2,
        });
        store.record_at(observe(1), 1000).unwrap();
        store.record_at(observe(2), 1001).unwrap();
        assert!(store.rotate().unwrap().is_some());
        store.record_at(observe(3), 1002).unwrap();
        drop(store);

        // Reopen once more so verified-prefix mark is written beside ops.jsonl.
        let _reopened = Store::open(Lock::take(root).unwrap(), key.clone(), None).unwrap();
        let index_dir = index::resolve_dir(None, root);
        assert_eq!(index_dir, root.join(INDEX_DIR));
        let _index = LedgerIndex::open(root, &index_dir, key.verifying_key()).unwrap();

        let mut observed = BTreeSet::new();
        for entry in fs::read_dir(root).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            let kind = classify(&name)
                .unwrap_or_else(|| panic!("undeclared entry in ledger root: {name}"));
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            match kind {
                EntryKind::SecretKey | EntryKind::WritableFile | EntryKind::ReplacedFile => {
                    assert!(meta.is_file(), "{name} should be a file");
                }
                EntryKind::WritableDir => {
                    assert!(meta.is_dir(), "{name} should be a dir");
                    assert_ne!(
                        meta.permissions().mode() & 0o077,
                        0,
                        "{name} must remain shareable"
                    );
                }
                EntryKind::PrivateDir => {
                    assert!(meta.is_dir(), "{name} should be a dir");
                    assert_eq!(
                        meta.permissions().mode() & 0o777,
                        0o700,
                        "{name} must be private 0700"
                    );
                }
            }
            observed.insert(name);
        }
        for expected in [
            KEY_FILE,
            PUBLIC_KEY_FILE,
            LOCK_FILE,
            LOG_FILE,
            ANCHOR_FILE,
            VERIFIED_FILE,
            MANIFEST_FILE,
            SEGMENTS_DIR,
            CHECKPOINTS_DIR,
            INDEX_DIR,
        ] {
            assert!(observed.contains(expected), "missing {expected}");
        }
    }

    #[test]
    fn rotation_preserves_acl_mask_bits_on_sealed_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for sub in [SEGMENTS_DIR, CHECKPOINTS_DIR] {
            let p = root.join(sub);
            fs::create_dir(&p).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o775)).unwrap();
        }
        let key = log::load_or_create_key(&log::key_path(root)).unwrap();
        let lock = Lock::take(root).unwrap();
        log::save_anchor(&lock, None, "c0").unwrap();
        drop(lock);

        let mut store = Store::open(Lock::take(root).unwrap(), key, None).unwrap();
        store.record_at(observe(1), 1000).unwrap();
        assert!(store.rotate().unwrap().is_some());
        for sub in [SEGMENTS_DIR, CHECKPOINTS_DIR] {
            let mode = fs::metadata(root.join(sub)).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o775, "{sub} lost group write/ACL mask bits");
        }
    }
}
