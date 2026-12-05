//! The ledger kept between passes, read forward: FieldmouseWorks/Conary#699.

use std::fs;
use std::io::Write;

use super::*;
use crate::id::ChangeId;
use crate::log::{Lock, lines_read, log_path, save_anchor};
use crate::op::{Actor, ActorKind, Body};

fn key() -> SigningKey {
    SigningKey::from_bytes(&[4; 32])
}

fn observe(store: &mut Store, pr: u64) {
    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: "o/r".parse().unwrap(),
            pr,
            author: Actor {
                kind: ActorKind::Person,
                login: "someone".into(),
                id: None,
                session: None,
            },
        })
        .unwrap();
}

/// A ledger in a directory of its own with `n` ops, and another writer of
/// it: whoever else appends, such as `cn`.
fn ledger_of(n: u64) -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let lock = Lock::take(dir.path()).unwrap();
    save_anchor(&lock, None, "c0").unwrap();
    let mut store = Store::open(lock, key(), None).unwrap();
    for pr in 0..n {
        observe(&mut store, pr);
    }
    (dir, store)
}

/// How many of the log's lines `then` read.
fn lines<T>(then: impl FnOnce() -> T) -> (T, u64) {
    let before = lines_read();
    let got = then();
    (got, lines_read() - before)
}

/// How many changes a read finds, and how many lines it read for them.
fn read(kept: &Kept) -> (usize, u64) {
    let (ledger, read) = lines(|| kept.read(&key().verifying_key()).unwrap());
    (ledger.changes().count(), read)
}

/// A pass that writes: its store opened from what's kept, under the lock,
/// as `anchor::open` opens it. How many changes it found, how many lines
/// it read, and the store.
fn open(kept: &Kept) -> Result<(usize, u64, Store), crate::store::StoreError> {
    let before = lines_read();
    let prepared = kept.prepare(&key());
    let lock = Lock::take(kept.dir()).unwrap();
    let store = Store::open_prepared(prepared, lock, key())?.finish()?;
    Ok((
        store.ledger().changes().count(),
        lines_read() - before,
        store,
    ))
}

fn whole(dir: &Path) -> usize {
    reader::read(dir, &key().verifying_key())
        .unwrap()
        .changes()
        .count()
}

/// A read after an append sees it, and reads that op alone: the rest it
/// read before. With nothing appended, it reads nothing.
#[test]
fn a_read_after_an_append_sees_it_and_reads_nothing_twice() {
    let (dir, mut other) = ledger_of(20);
    let kept = Kept::new(dir.path());
    assert_eq!(read(&kept), (20, 20));
    assert_eq!(read(&kept), (20, 0), "read an op twice");
    observe(&mut other, 100);
    assert_eq!(read(&kept), (21, 1), "read more than the append");
    assert_eq!(read(&kept), (21, 0), "read an op twice");
    assert_eq!(whole(dir.path()), 21);
}

/// A pass that writes opens its store from what's kept, reads under the
/// lock only what other writers appended since, and what it wrote itself is
/// never read again: not by the next pass that writes, nor the next that
/// reads.
#[test]
fn a_store_opened_from_it_reads_only_what_others_appended() {
    let (dir, mut other) = ledger_of(20);
    let kept = Kept::new(dir.path());
    let (changes, read_, mut store) = open(&kept).unwrap();
    assert_eq!((changes, read_), (20, 20));
    observe(&mut store, 200);
    kept.keep(store);
    observe(&mut other, 100);
    observe(&mut other, 101);
    let (changes, read_, mut store) = open(&kept).unwrap();
    assert_eq!(
        (changes, read_),
        (23, 2),
        "read more than the other writer's two"
    );
    // Another writer appends while the pass runs: its store reads it as it
    // writes, and keeps it.
    observe(&mut other, 102);
    observe(&mut store, 201);
    assert_eq!(store.ledger().changes().count(), 25);
    kept.keep(store);
    assert_eq!(read(&kept), (25, 0), "read an op twice");
    let (changes, read_, store) = open(&kept).unwrap();
    assert_eq!((changes, read_), (25, 0), "read an op twice");
    kept.keep(store);
    assert_eq!(whole(dir.path()), 25);
}

/// While one pass holds what's kept, another, of another repository,
/// reads the log whole, as before: nothing waits and nothing's copied. The
/// one with the most ops is kept after.
#[test]
fn a_pass_beside_another_reads_whole_and_the_newest_is_kept() {
    let (dir, mut other) = ledger_of(5);
    let kept = Kept::new(dir.path());
    read(&kept);
    let (first, read_) = lines(|| kept.read(&key().verifying_key()).unwrap());
    assert_eq!(read_, 0);
    observe(&mut other, 100);
    let (_, read_, store) = open(&kept).unwrap();
    assert_eq!(read_, 6, "the pass beside it didn't read whole");
    kept.keep(store);
    drop(first);
    assert_eq!(read(&kept), (6, 0), "the older was kept");
}

/// A log replaced, cut short or edited in place, the same size, is read
/// whole again, by a pass that reads and by one that writes, and that read
/// decides: never the ledger kept from before.
#[test]
fn a_log_replaced_cut_short_or_edited_is_read_whole_again() {
    let replace = |dir: &Path| {
        let copy = dir.join("copy");
        fs::copy(log_path(dir), &copy).unwrap();
        fs::rename(&copy, log_path(dir)).unwrap();
    };
    let cut = |dir: &Path| {
        let text = fs::read_to_string(log_path(dir)).unwrap();
        let (kept, _) = text.trim_end().rsplit_once('\n').unwrap();
        fs::write(log_path(dir), format!("{kept}\n")).unwrap();
    };
    let edit = |dir: &Path| {
        let text = fs::read_to_string(log_path(dir)).unwrap();
        let edited = text.replacen("someone", "somebdy", 1);
        assert_eq!(edited.len(), text.len());
        let mut file = fs::File::options().write(true).open(log_path(dir)).unwrap();
        file.write_all(edited.as_bytes()).unwrap();
    };
    for writes in [false, true] {
        // The very same bytes, in a new file.
        let (dir, _) = ledger_of(4);
        let kept = Kept::new(dir.path());
        read(&kept);
        replace(dir.path());
        if writes {
            let (changes, read_, store) = open(&kept).unwrap();
            assert_eq!((changes, read_), (4, 4), "a replaced log was read on from");
            kept.keep(store);
        } else {
            assert_eq!(read(&kept), (4, 4), "a replaced log was read on from");
        }
        // One whole op cut from its end: only an anchor tells that from a
        // log that never had it, so it's what a whole read gives.
        cut(dir.path());
        if writes {
            let (changes, read_, _) = open(&kept).unwrap();
            assert_eq!((changes, read_), (3, 3), "a shorter log was read on from");
        } else {
            assert_eq!(read(&kept), (3, 3), "a shorter log was read on from");
        }
        // Edited the same size: refused, as by a whole read.
        let (dir, _) = ledger_of(4);
        let kept = Kept::new(dir.path());
        read(&kept);
        edit(dir.path());
        if writes {
            assert!(open(&kept).is_err(), "an edited log was read on from");
        } else {
            assert!(kept.read(&key().verifying_key()).is_err());
        }
        assert!(reader::read(dir.path(), &key().verifying_key()).is_err());
    }
}

/// What one key verified isn't read on from under another: its read is
/// whole, and fails as a whole read under that key does.
#[test]
fn another_key_reads_whole() {
    let (dir, _) = ledger_of(3);
    let kept = Kept::new(dir.path());
    read(&kept);
    let other = SigningKey::from_bytes(&[5; 32]).verifying_key();
    assert!(kept.read(&other).is_err(), "read on under another key");
    assert!(reader::read(dir.path(), &other).is_err());
}

/// A pass that panicked gives back nothing it held: the next reads whole.
#[test]
fn a_pass_that_panicked_gives_nothing_back() {
    let (dir, _) = ledger_of(3);
    let kept = Kept::new(dir.path());
    read(&kept);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _held = kept.read(&key().verifying_key()).unwrap();
        panic!("a pass that panicked");
    }));
    assert!(panicked.is_err());
    assert_eq!(read(&kept), (3, 3));
}

/// A store whose append failed partway isn't kept: the file may not end
/// where it thinks. The next pass reads whole and mends the line.
#[test]
fn a_store_whose_append_failed_is_not_kept() {
    let (dir, _) = ledger_of(3);
    let kept = Kept::new(dir.path());
    let (_, _, mut store) = open(&kept).unwrap();
    store.fail_next_write();
    let change = ChangeId::new().unwrap();
    let failed = store.record(Body::Observe {
        change,
        repo: "o/r".parse().unwrap(),
        pr: 9,
        author: Actor {
            kind: ActorKind::Person,
            login: "someone".into(),
            id: None,
            session: None,
        },
    });
    assert!(failed.is_err());
    kept.keep(store);
    let (changes, read_, _) = open(&kept).unwrap();
    assert_eq!((changes, read_), (3, 3));
}

/// An op that verifies but doesn't apply, appended by a writer that didn't
/// check it: a pass that reads forward onto it, or a store that catches up
/// onto it, keeps nothing, and every read after fails as a whole read
/// does, never giving the ledger from before it.
#[test]
fn an_op_that_doesnt_apply_keeps_nothing() {
    let unchecked = |dir: &Path| {
        let (mut log, _) = log::OpLog::open(Lock::take(dir).unwrap(), key(), None).unwrap();
        let (mut writer, _) = log.writer().unwrap();
        let change = ChangeId::new().unwrap();
        writer.append(Body::Close { change }, 1).unwrap();
    };
    // Read forward onto it.
    let (dir, _) = ledger_of(3);
    let kept = Kept::new(dir.path());
    read(&kept);
    unchecked(dir.path());
    assert!(reader::read(dir.path(), &key().verifying_key()).is_err());
    assert!(kept.read(&key().verifying_key()).is_err());
    assert!(kept.read(&key().verifying_key()).is_err());
    // Caught up onto by a store as it writes.
    let (dir, _) = ledger_of(3);
    let kept = Kept::new(dir.path());
    let (_, _, mut store) = open(&kept).unwrap();
    unchecked(dir.path());
    assert!(store.refresh().is_err());
    kept.keep(store);
    assert!(kept.read(&key().verifying_key()).is_err());
    assert!(open(&kept).is_err());
}

/// Across a rotation another writer made, what's kept is read again from
/// the newest checkpoint: the active log's ops alone, none sealed read
/// twice, none lost.
#[test]
fn a_rotation_is_read_from_its_checkpoint() {
    let (dir, mut other) = ledger_of(20);
    let kept = Kept::new(dir.path());
    assert_eq!(read(&kept), (20, 20));
    other.rotate().unwrap().unwrap();
    observe(&mut other, 100);
    assert_eq!(read(&kept), (21, 1), "read a sealed op");
    let (changes, read_, mut store) = open(&kept).unwrap();
    assert_eq!((changes, read_), (21, 0), "read an op twice");
    observe(&mut store, 200);
    kept.keep(store);
    other.rotate().unwrap().unwrap();
    let (changes, read_, store) = open(&kept).unwrap();
    assert_eq!((changes, read_), (22, 0), "read a sealed op");
    kept.keep(store);
    assert_eq!(read(&kept), (22, 0), "read an op twice");
    assert_eq!(whole(dir.path()), 22);
}
