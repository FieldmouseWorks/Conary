//! Each part of the log is read once: the lines a mark covers are hashed
//! as they're read rather than before, a sealed segment is decompressed
//! once, and loading the manifest checks the newest checkpoint's signature
//! alone, which vouches for the ones before it. The bytes read are the
//! kernel's count, for this thread.

use std::fs;
use std::path::Path;

use super::key;
use crate::id::ChangeId;
use crate::log::*;
use crate::op::{Actor, ActorKind, Body};
use crate::{Store, reader};

/// Bytes this thread has read so far, as the kernel counts them: Linux
/// keeps the count in `/proc`, so the tests that count are Linux's alone.
#[cfg(target_os = "linux")]
fn bytes_read() -> u64 {
    let io = fs::read_to_string("/proc/thread-self/io").unwrap();
    io.lines()
        .find_map(|l| l.strip_prefix("rchar: "))
        .unwrap()
        .parse()
        .unwrap()
}

/// The bytes `f` reads, and what it gives.
#[cfg(target_os = "linux")]
fn reading<T>(f: impl FnOnce() -> T) -> (u64, T) {
    let before = bytes_read();
    let out = f();
    (bytes_read() - before, out)
}

/// An intent of about 2 KiB of text that doesn't compress, so a few ops
/// make a log big enough to count its reads by.
fn intent(change: ChangeId, n: u64) -> Body {
    let body: Vec<String> = (0..32u64)
        .map(|i| {
            let seed = [n.to_le_bytes(), i.to_le_bytes()].concat();
            blake3::hash(&seed).to_hex().to_string()
        })
        .collect();
    Body::Intent {
        change,
        summary: format!("intent {n:06}"),
        body: body.join(" "),
        task: None,
    }
}

/// A ledger at `dir` holding `ops` ops, one change observed and then its
/// intents, the `n`th op at time `1000 * n`, rotating before an op once the
/// active log holds `rotate`; then opened again, so its writer marks what
/// it verified.
fn ledger(dir: &Path, ops: u64, rotate: usize) {
    let lock = Lock::take(dir).unwrap();
    save_anchor(&lock, None, "c0").unwrap();
    drop(lock);
    let mut store = Store::open(Lock::take(dir).unwrap(), key(), None).unwrap();
    store.set_rotation(Rotation {
        max_bytes: u64::MAX,
        max_ops: rotate,
    });
    let change = ChangeId::new().unwrap();
    let observe = Body::Observe {
        change,
        repo: "o/r".parse().unwrap(),
        pr: 1,
        author: Actor {
            kind: ActorKind::Person,
            login: "someone".into(),
            id: None,
            session: None,
        },
    };
    store.record_at(observe, 1000).unwrap();
    for n in 2..=ops {
        store.record_at(intent(change, n), 1000 * n as i64).unwrap();
    }
    drop(store);
    drop(Store::open(Lock::take(dir).unwrap(), key(), None).unwrap());
}

fn manifest(dir: &Path) -> Manifest {
    Manifest::load(dir, &key().verifying_key())
        .unwrap()
        .unwrap()
}

#[test]
#[cfg(target_os = "linux")]
fn a_marked_active_log_is_read_once() {
    let dir = tempfile::tempdir().unwrap();
    ledger(dir.path(), 150, usize::MAX);
    let size = fs::metadata(dir.path().join("ops.jsonl")).unwrap().len();
    let mark = Mark::load(dir.path()).unwrap();
    assert_eq!(mark.len() as u64, size, "the writer marked all of it");

    let key = key().verifying_key();
    let (each, all) = reading(|| read(dir.path(), &key, None).unwrap());
    let (marked, trusted) = reading(|| read_marked(dir.path(), &key, None).unwrap());
    assert_eq!(trusted, all);
    assert_eq!(all.len(), 150);
    assert!(each >= size, "{each} bytes read of a {size}-byte log");
    // Hashing the marked lines before reading them read them twice.
    assert!(
        marked < each + size / 2,
        "{marked} bytes read trusting the mark, {each} not, of a {size}-byte log"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn a_sealed_segment_is_decompressed_once() {
    let dir = tempfile::tempdir().unwrap();
    ledger(dir.path(), 121, 60);
    let segments = manifest(dir.path()).segments;
    assert_eq!(segments.len(), 2);
    let sealed: u64 = segments
        .iter()
        .map(|s| fs::metadata(dir.path().join(&s.file)).unwrap().len())
        .sum();

    let key = key().verifying_key();
    let (each, all) = reading(|| read(dir.path(), &key, None).unwrap());
    let (vouched, trusted) = reading(|| read_marked(dir.path(), &key, None).unwrap());
    assert_eq!(trusted, all);
    assert_eq!(all.len(), 121);
    assert!(each >= sealed, "{each} bytes read of {sealed} sealed");
    // Hashing a segment before reading it decompressed it twice.
    assert!(
        vouched < each + sealed / 2,
        "{vouched} bytes read trusting the checkpoints, {each} not, of {sealed} sealed"
    );
}

#[test]
fn a_read_that_stops_inside_a_segment_hashes_the_rest_before_it_counts() {
    let dir = tempfile::tempdir().unwrap();
    // One segment, far bigger than a read's buffer, and an op after it.
    ledger(dir.path(), 151, 150);
    let key = key().verifying_key();
    let segment = manifest(dir.path()).segments[0].clone();
    assert!(segment.bytes > 4 * 64 * 1024, "{} bytes", segment.bytes);
    // As it stood at op 2's time: the read stops at op 3, with the rest of
    // the segment unread.
    let at = reader::read_at(dir.path(), &key, 2500).unwrap();
    let change = at.changes().next().unwrap();
    assert_eq!(change.intent.as_ref().unwrap().summary, "intent 000002");

    // The segment's last op edited, past where the read stops.
    let path = dir.path().join(&segment.file);
    let mut bytes = zstd::decode_all(fs::File::open(&path).unwrap()).unwrap();
    let text = String::from_utf8(bytes.clone()).unwrap();
    let last = text.rfind("intent 000150").unwrap();
    bytes[last..last + 13].copy_from_slice(b"intent 999999");
    fs::write(&path, zstd::encode_all(bytes.as_slice(), 3).unwrap()).unwrap();
    let err = reader::read_at(dir.path(), &key, 2500).unwrap_err();
    assert!(
        err.to_string()
            .contains("don't hash as its checkpoint signed"),
        "{err}"
    );
}

#[test]
fn the_newest_checkpoint_vouches_for_the_older_ones_whose_signatures_are_checked_when_used() {
    let fresh = || {
        let dir = tempfile::tempdir().unwrap();
        ledger(dir.path(), 8, 3);
        let m = manifest(dir.path());
        assert_eq!(m.checkpoints.len(), 2);
        (dir, m)
    };
    let write = |dir: &Path, m: &Manifest| {
        let text = serde_json::to_vec_pretty(m).unwrap();
        fs::write(dir.join("manifest.json"), text).unwrap();
    };
    let key = key().verifying_key();

    // The older checkpoint's signature changed: the manifest still loads,
    // the newest checkpoint vouching for it, and reads from the newest
    // read; reading the older one's state, or verifying, checks it.
    let (dir, mut m) = fresh();
    m.checkpoints[0].header.sig = "ab".repeat(64);
    write(dir.path(), &m);
    assert_eq!(Manifest::load(dir.path(), &key).unwrap(), Some(m.clone()));
    assert_eq!(read_marked(dir.path(), &key, None).unwrap().len(), 8);
    let ledger = reader::read(dir.path(), &key).unwrap();
    let change = ledger.changes().next().unwrap();
    assert_eq!(change.intent.as_ref().unwrap().summary, "intent 000008");
    let head = read(dir.path(), &key, None)
        .unwrap()
        .last()
        .map(|op| Anchor { seq: 8, op: op.id });
    assert!(verify(dir.path(), &key, head.as_slice(), false).is_err());
    assert!(verify(dir.path(), &key, head.as_slice(), true).is_err());
    let older = m.checkpoints[0].header.max_at;
    assert!(reader::read_at(dir.path(), &key, older).is_err());

    // What the older one says changed: the newest signed its digest.
    let (dir, mut m) = fresh();
    m.checkpoints[0].header.state_blake3 = "0".repeat(64);
    write(dir.path(), &m);
    assert!(Manifest::load(dir.path(), &key).is_err());

    // A signature that isn't one, or a format this build doesn't read, is
    // refused as it loads.
    let (dir, mut m) = fresh();
    m.checkpoints[0].header.sig = "not hex".into();
    write(dir.path(), &m);
    assert!(Manifest::load(dir.path(), &key).is_err());
    let (dir, mut m) = fresh();
    m.checkpoints[0].header.format_version += 1;
    write(dir.path(), &m);
    assert!(Manifest::load(dir.path(), &key).is_err());

    // The newest's own signature is checked as it loads.
    let (dir, mut m) = fresh();
    m.checkpoints[1].header.sig = "ab".repeat(64);
    write(dir.path(), &m);
    assert!(Manifest::load(dir.path(), &key).is_err());
}

#[test]
fn a_mark_that_doesnt_vouch_has_what_it_covered_checked_again_and_unchanged() {
    // A mark kept from another log of the same key: what it covers is taken
    // on its word, doesn't hash as it signed, and is read again, every
    // signature checked.
    let (marked, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    ledger(marked.path(), 3, usize::MAX);
    ledger(other.path(), 8, usize::MAX);
    let log = marked.path().join("ops.jsonl");
    fs::copy(other.path().join("ops.jsonl"), &log).unwrap();
    let key = key().verifying_key();
    let mark = Mark::load(marked.path()).unwrap();
    assert!((mark.len() as u64) < fs::metadata(&log).unwrap().len());
    let want = read(other.path(), &key, None).unwrap();
    let before = lines_read();
    assert_eq!(read_marked(marked.path(), &key, None).unwrap(), want);
    // The three lines the mark covered (the logs' lines are as long), read
    // twice.
    assert_eq!(lines_read() - before, 8 + 3);

    // Cut between the read and the second look: what was taken isn't
    // there to check.
    let text = fs::read_to_string(&log).unwrap();
    let two: String = text.split_inclusive('\n').take(2).collect();
    let cut = log.clone();
    let _hook = stream::tests::on(stream::tests::Stage::Rechecking, move || {
        fs::write(&cut, &two).unwrap();
    });
    let err = read_marked(marked.path(), &key, None).unwrap_err();
    assert!(
        err.to_string().contains("changed while it was read"),
        "{err}"
    );
}
