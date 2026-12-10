//! Verifies that Conary's exported ledger layout (`layout`) covers every
//! top-level file and directory produced by `log`, `LedgerIndex`, `Cache`
//! (including legacy store retirement), and `train` locks.
use conary_core::id::ChangeId;
use conary_core::index::{self, LedgerIndex};
use conary_core::log::{self, Lock};
use conary_core::op::{Actor, ActorKind, Body, Repo};
use conary_core::policy::Paths;
use conary_core::{CandidateId, Store};
use conary_flow::api::{
    Annotation, ApiError, CheckRun, Comment, Commit, Event, History, PullRequest, Pulls, Review,
    Source, Status,
};
use conary_flow::attest::{Actions, Artifact, Job, Key};
use conary_flow::branches::{Branches, Merged};
use conary_flow::cache::Cache;
use conary_flow::ingest::Config as IngestConfig;
use conary_flow::layout::{self, EntryKind};
use conary_flow::train::{self, Forge, Mark, Message, PrMerge, TrainError, WorkflowRun};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;

struct Stub;

impl Source for Stub {
    fn diff(&self, _: &str, _: &str, _: &str) -> Result<String, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn comments(&self, _: &str, _: u64) -> Result<Vec<Comment>, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn compare_commits(&self, _: &str, _: &str, _: &str) -> Result<History, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn pull(&self, _: &str, _: u64) -> Result<PullRequest, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn pulls(&self, _: &str, _: Pulls) -> Result<Vec<PullRequest>, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn check_runs(&self, _: &str, _: &str) -> Result<Vec<CheckRun>, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn annotations(&self, _: &str, _: u64) -> Result<Vec<Annotation>, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn statuses(&self, _: &str, _: &str) -> Result<Vec<Status>, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn reviews(&self, _: &str, _: u64) -> Result<Vec<Review>, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn commit(&self, _: &str, _: &str) -> Result<Commit, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn commit_pulls(&self, _: &str, _: &str) -> Result<Vec<u64>, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn timeline(&self, _: &str, _: u64) -> Result<Vec<Event>, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn merge_base(&self, _: &str, _: &str, _: &str) -> Result<String, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn files(&self, _: &str, _: &str, _: &str) -> Result<Paths, ApiError> {
        Err(ApiError::new("unused"))
    }
}

impl Branches for Stub {
    fn default_branch(&self, _: &str) -> Result<String, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn branch(&self, _: &str, _: &str) -> Result<Option<String>, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn branches(&self, _: &str, _: &str) -> Result<Vec<String>, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn create_branch(&self, _: &str, _: &str, _: &str) -> Result<(), ApiError> {
        Err(ApiError::new("unused"))
    }
    fn delete_branch(&self, _: &str, _: &str) -> Result<(), ApiError> {
        Err(ApiError::new("unused"))
    }
    fn merge(&self, _: &str, _: &str, _: &str, _: &str) -> Result<Merged, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn tree(&self, _: &str, _: &str) -> Result<String, ApiError> {
        Err(ApiError::new("unused"))
    }
}

impl Actions for Stub {
    fn job(&self, _: &str, _: u64) -> Result<Option<Job>, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn artifacts(&self, _: &str, _: u64) -> Result<Vec<Artifact>, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn artifact(&self, _: &str, _: u64) -> Result<Vec<u8>, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn keys(&self) -> Result<Vec<Key>, ApiError> {
        Err(ApiError::new("unused"))
    }
}

impl Forge for Stub {
    fn mark(&self, _: &str, _: &str, _: Mark, _: &str, _: Option<&str>) -> Result<(), ApiError> {
        Err(ApiError::new("unused"))
    }
    fn land(&self, _: &str, _: u64, _: &str, _: &Message) -> Result<PrMerge, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn workflow_run(&self, _: &str, _: u64) -> Result<WorkflowRun, ApiError> {
        Err(ApiError::new("unused"))
    }
    fn rerun(&self, _: &str, _: u64) -> Result<(), ApiError> {
        Err(ApiError::new("unused"))
    }
}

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

    // Taking a repo train lock creates `<ledger>/train/<sha256>.lock`.
    let repo: Repo = "o/r".parse().unwrap();
    let candidate = CandidateId::new().unwrap();
    let res = train::drop_candidate_if(
        &mut store,
        &Stub,
        &Stub,
        &IngestConfig::default(),
        &repo,
        candidate,
        || Err("stop after train lock".into()),
    );
    assert!(matches!(res, Err(TrainError::Refused(_))), "{res:?}");
    drop(store);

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
