use ed25519_dalek::SigningKey;

use super::*;
use crate::Store;
use crate::index::LedgerIndex;
use crate::log::{self, Lock};

/// A ready `ledger-index.db` in `<dir>/index`, built from an empty ledger.
fn ready(dir: &Path) -> std::path::PathBuf {
    let (ledger, index) = (dir.join("ledger"), dir.join("index"));
    fs::create_dir_all(&ledger).unwrap();
    let key = SigningKey::from_bytes(&[7; 32]);
    let lock = Lock::take(&ledger).unwrap();
    log::save_anchor(&lock, None, "c0").unwrap();
    drop(Store::open(lock, key.clone(), None).unwrap());
    drop(LedgerIndex::open(&ledger, &index, key.verifying_key()).unwrap());
    index
}

fn why(index_dir: &Path) -> Unopened {
    match ReadOnlyLedgerIndex::open(index_dir) {
        Ok(_) => panic!("{} opened", index_dir.display()),
        Err(why) => why,
    }
}

/// A ready index opens; one rewritten to an older schema, or to a build
/// that isn't complete, is not ready.
#[test]
fn a_ready_index_opens_and_one_not_ready_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let index = ready(dir.path());
    ReadOnlyLedgerIndex::open(&index).unwrap();

    let rewrite = |sql: &str| {
        let conn = Connection::open(index.join(DB)).unwrap();
        conn.execute_batch(sql).unwrap();
    };
    rewrite("UPDATE meta SET complete = 0");
    assert!(matches!(why(&index), Unopened::NotReady));
    rewrite("UPDATE meta SET complete = 1");
    ReadOnlyLedgerIndex::open(&index).unwrap();
    rewrite("PRAGMA user_version = 0");
    assert!(matches!(why(&index), Unopened::NotReady));
}

/// No `ledger-index.db` is absent, and nothing a path names that isn't one:
/// a directory, nor a link even to a ready one, nor an empty file.
#[test]
fn an_index_absent_or_not_a_ready_file_says_which() {
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    assert!(matches!(why(&empty), Unopened::Absent));
    assert!(matches!(why(&dir.path().join("none")), Unopened::Absent));

    let a_dir = dir.path().join("a-dir");
    fs::create_dir_all(a_dir.join(DB)).unwrap();
    assert!(matches!(why(&a_dir), Unopened::NotReady));

    let target = ready(dir.path()).join(DB);
    let linked = dir.path().join("linked");
    fs::create_dir_all(&linked).unwrap();
    std::os::unix::fs::symlink(&target, linked.join(DB)).unwrap();
    assert!(matches!(why(&linked), Unopened::NotReady));

    let zero = dir.path().join("zero");
    fs::create_dir_all(&zero).unwrap();
    fs::write(zero.join(DB), b"").unwrap();
    assert!(matches!(why(&zero), Unopened::NotReady));
}

/// An index that fails to open or read is an error, never absent: a file
/// that isn't a database, or an index directory that is a file.
#[test]
fn an_index_that_fails_to_open_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let garbage = dir.path().join("garbage");
    fs::create_dir_all(&garbage).unwrap();
    fs::write(garbage.join(DB), [0x5a; 4096]).unwrap();
    assert!(
        matches!(why(&garbage), Unopened::Failed(IndexError::Sqlite(_))),
        "{:?}",
        why(&garbage)
    );

    let a_file = dir.path().join("a-file");
    fs::write(&a_file, b"").unwrap();
    assert!(
        matches!(why(&a_file), Unopened::Failed(IndexError::Io(_))),
        "{:?}",
        why(&a_file)
    );
}
