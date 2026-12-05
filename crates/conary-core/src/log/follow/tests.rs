use super::*;
use crate::Store;
use crate::id::ChangeId;
use crate::log::{Lock, lines_read, log_path, save_anchor};
use crate::op::{Actor, ActorKind, Body};
use std::fs;
use std::io::Write;

fn key() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[4; 32])
}

/// A ledger in `dir` with `n` ops, and the store that wrote them.
fn ledger(dir: &Path, n: u64) -> Store {
    let lock = Lock::take(dir).unwrap();
    save_anchor(&lock, None, "c0").unwrap();
    let mut store = Store::open(lock, key(), None).unwrap();
    for pr in 0..n {
        observe(&mut store, pr);
    }
    store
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

fn read(follow: &Follow, dir: &Path) -> Step {
    match follow.next(dir, &key().verifying_key()).unwrap() {
        Next::Read(step) => step,
        Next::Restart => panic!("restarted"),
    }
}

fn restarts(follow: &Follow, dir: &Path) -> bool {
    matches!(
        follow.next(dir, &key().verifying_key()).unwrap(),
        Next::Restart
    )
}

#[test]
fn it_reads_only_what_was_appended_and_nothing_twice() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = ledger(dir.path(), 3);
    let (mut follow, ops) = Follow::start(dir.path(), &key().verifying_key()).unwrap();
    assert_eq!(ops.len(), 3);
    observe(&mut store, 10);
    observe(&mut store, 11);
    let before = lines_read();
    let step = read(&follow, dir.path());
    assert_eq!(lines_read() - before, 2, "read more than the two appended");
    assert_eq!(step.ops.len(), 2);
    follow.take(&step);
    assert_eq!(follow.ops(), 5);
    let before = lines_read();
    let step = read(&follow, dir.path());
    assert!(step.is_empty());
    assert_eq!(lines_read() - before, 0, "read an op twice");
}

#[test]
fn a_log_replaced_cut_short_or_edited_starts_again() {
    let key = key().verifying_key();
    // Replaced by a rename, with the very same bytes: a new file.
    let dir = tempfile::tempdir().unwrap();
    ledger(dir.path(), 3);
    let (follow, _) = Follow::start(dir.path(), &key).unwrap();
    let copy = dir.path().join("copy");
    fs::copy(log_path(dir.path()), &copy).unwrap();
    fs::rename(&copy, log_path(dir.path())).unwrap();
    assert!(restarts(&follow, dir.path()), "a replaced log was followed");
    // Cut short.
    let (follow, _) = Follow::start(dir.path(), &key).unwrap();
    let len = fs::metadata(log_path(dir.path())).unwrap().len();
    fs::File::options()
        .write(true)
        .open(log_path(dir.path()))
        .unwrap()
        .set_len(len - 1)
        .unwrap();
    assert!(restarts(&follow, dir.path()), "a shorter log was followed");
    // Edited in place, the same size.
    let dir = tempfile::tempdir().unwrap();
    ledger(dir.path(), 3);
    let (follow, _) = Follow::start(dir.path(), &key).unwrap();
    let text = fs::read_to_string(log_path(dir.path())).unwrap();
    let edited = text.replacen("someone", "somebdy", 1);
    assert_eq!(edited.len(), text.len());
    let mut file = fs::File::options()
        .write(true)
        .open(log_path(dir.path()))
        .unwrap();
    file.write_all(edited.as_bytes()).unwrap();
    drop(file);
    assert!(restarts(&follow, dir.path()), "an edited log was followed");
    // A log removed, which held ops.
    fs::remove_file(log_path(dir.path())).unwrap();
    assert!(restarts(&follow, dir.path()));
}

/// A line still being written is left for the next read: no error, no
/// mend, and it's read once it's whole.
#[test]
fn a_line_still_being_written_waits_for_the_next_read() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = ledger(dir.path(), 2);
    observe(&mut store, 5);
    let log = log_path(dir.path());
    let text = fs::read_to_string(&log).unwrap();
    let (kept, last) = text.trim_end().rsplit_once('\n').unwrap();
    // Back to before the last line, then it comes in two parts.
    fs::write(&log, format!("{kept}\n")).unwrap();
    let dir_ino = dir.path();
    let (mut follow, ops) = Follow::start(dir_ino, &key().verifying_key()).unwrap();
    assert_eq!(ops.len(), 2);
    let half = last.len() / 2;
    let mut file = fs::File::options().append(true).open(&log).unwrap();
    file.write_all(&last.as_bytes()[..half]).unwrap();
    let size = fs::metadata(&log).unwrap().len();
    let step = read(&follow, dir.path());
    assert!(step.is_empty(), "read a line not yet whole");
    assert_eq!(fs::metadata(&log).unwrap().len(), size, "mended the log");
    follow.take(&step);
    file.write_all(&last.as_bytes()[half..]).unwrap();
    file.write_all(b"\n").unwrap();
    let step = read(&follow, dir.path());
    assert_eq!(step.ops.len(), 1);
}

/// A line appended with a signature that doesn't verify is refused by a
/// forward read as by a whole one.
#[test]
fn a_bad_signature_appended_is_refused_as_by_a_whole_read() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = ledger(dir.path(), 2);
    let (follow, _) = Follow::start(dir.path(), &key().verifying_key()).unwrap();
    observe(&mut store, 5);
    let log = log_path(dir.path());
    let text = fs::read_to_string(&log).unwrap();
    let (kept, last) = text.trim_end().rsplit_once('\n').unwrap();
    // One hex digit of the signature changed.
    let at = last.find("\"sig\":\"").unwrap() + 7;
    let digit = if &last[at..=at] == "0" { "1" } else { "0" };
    let forged = format!("{}{digit}{}", &last[..at], &last[at + 1..]);
    fs::write(&log, format!("{kept}\n{forged}\n")).unwrap();
    // The rewrite is a new size and the same file, so it's read forward.
    let forward = follow.next(dir.path(), &key().verifying_key());
    let whole = crate::log::read(dir.path(), &key().verifying_key(), None);
    let said = |e: LogError| e.to_string();
    assert_eq!(
        forward.err().map(said),
        whole.err().map(said),
        "a forward read and a whole one disagree"
    );
}

/// Trailing bytes without a newline that are not a torn JSON write — malformed
/// bytes, invalid UTF-8, or a complete op with a bad signature — are refused by
/// a forward read just as by a whole read.
#[test]
fn an_unterminated_corrupt_tail_is_refused_as_by_a_whole_read() {
    let public = key().verifying_key();
    let said = |e: LogError| e.to_string();

    // Malformed non-JSON bytes and invalid UTF-8 appended without a newline.
    for junk in [b"not json".as_slice(), b"\xff\xfe".as_slice()] {
        let dir = tempfile::tempdir().unwrap();
        ledger(dir.path(), 2);
        let (follow, _) = Follow::start(dir.path(), &public).unwrap();
        let mut file = fs::File::options()
            .append(true)
            .open(log_path(dir.path()))
            .unwrap();
        file.write_all(junk).unwrap();
        drop(file);
        let whole = crate::log::read(dir.path(), &public, None);
        let forward = follow.next(dir.path(), &public);
        assert!(whole.is_err());
        assert_eq!(
            forward.err().map(said),
            whole.err().map(said),
            "forward read disagreed with whole read on {junk:?}"
        );
    }

    // Complete op with a bad signature and no trailing newline.
    let dir = tempfile::tempdir().unwrap();
    let mut store = ledger(dir.path(), 2);
    let (follow, _) = Follow::start(dir.path(), &public).unwrap();
    observe(&mut store, 5);
    let log = log_path(dir.path());
    let text = fs::read_to_string(&log).unwrap();
    let (kept, last) = text.trim_end().rsplit_once('\n').unwrap();
    let at = last.find("\"sig\":\"").unwrap() + 7;
    let digit = if &last[at..=at] == "0" { "1" } else { "0" };
    let forged = format!("{}{digit}{}", &last[..at], &last[at + 1..]);
    fs::write(&log, format!("{kept}\n{forged}")).unwrap();
    let whole = crate::log::read(dir.path(), &public, None);
    let forward = follow.next(dir.path(), &public);
    assert!(whole.is_err());
    assert_eq!(
        forward.err().map(said),
        whole.err().map(said),
        "forward read disagreed with whole read on unterminated forged op"
    );
}

/// A complete valid op appended without a trailing newline causes a restart
/// rather than being silently discarded.
#[test]
fn a_complete_unterminated_op_restarts_instead_of_being_discarded() {
    let public = key().verifying_key();
    let dir = tempfile::tempdir().unwrap();
    let mut store = ledger(dir.path(), 2);
    observe(&mut store, 5);
    let log = log_path(dir.path());
    let text = fs::read_to_string(&log).unwrap();
    let (kept, last) = text.trim_end().rsplit_once('\n').unwrap();
    fs::write(&log, format!("{kept}\n")).unwrap();
    let (follow, ops) = Follow::start(dir.path(), &public).unwrap();
    assert_eq!(ops.len(), 2);
    let mut file = fs::File::options().append(true).open(&log).unwrap();
    file.write_all(last.as_bytes()).unwrap();
    drop(file);
    assert!(
        restarts(&follow, dir.path()),
        "a complete unterminated op must restart, not be skipped"
    );
}

#[test]
fn the_anchor_is_checked_against_what_was_read_and_appended() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = ledger(dir.path(), 2);
    let (follow, _) = Follow::start(dir.path(), &key().verifying_key()).unwrap();
    observe(&mut store, 5);
    let head = store.head().unwrap();
    let step = read(&follow, dir.path());
    follow
        .holds(dir.path(), &key().verifying_key(), &step, head)
        .unwrap();
    let first = Anchor {
        seq: 1,
        op: crate::log::read(dir.path(), &key().verifying_key(), None).unwrap()[0].id,
    };
    follow
        .holds(dir.path(), &key().verifying_key(), &step, first)
        .unwrap();
    let past = Anchor {
        seq: head.seq + 1,
        op: head.op,
    };
    assert!(
        follow
            .holds(dir.path(), &key().verifying_key(), &step, past)
            .is_err()
    );
    let wrong = Anchor {
        seq: 2,
        op: head.op,
    };
    assert!(
        follow
            .holds(dir.path(), &key().verifying_key(), &step, wrong)
            .is_err()
    );
}

/// Writes `n` signed ops after `parent` to `file`, each line about
/// `size` bytes, as a writer appends them but with no sync between: a log
/// of a real one's size, made in seconds. The last op's id.
fn write_ops(
    file: &mut fs::File,
    key: &ed25519_dalek::SigningKey,
    mut parent: Option<OpId>,
    from: u64,
    n: u64,
    size: usize,
) -> Option<OpId> {
    use ed25519_dalek::Signer;
    let mut out = std::io::BufWriter::with_capacity(1 << 20, file);
    for pr in from..from + n {
        let op = crate::op::Unsigned {
            parent,
            at: 1_700_000_000_000 + pr as i64,
            body: Body::Observe {
                change: ChangeId::new().unwrap(),
                repo: "o/r".parse().unwrap(),
                pr,
                author: Actor {
                    kind: ActorKind::Person,
                    login: "x".repeat(size.saturating_sub(330)),
                    id: None,
                    session: None,
                },
            },
        };
        let json = serde_json::to_string(&op).unwrap();
        let id = OpId::of(json.as_bytes());
        let sig = key.sign(id.as_bytes());
        let hex: String = sig.to_bytes().iter().map(|b| format!("{b:02x}")).collect();
        writeln!(out, "{{\"id\":\"{id}\",\"sig\":\"{hex}\",\"op\":{json}}}").unwrap();
        parent = Some(id);
    }
    parent
}

/// What reading forward costs beside reading whole, on a log the size of a
/// real one: run by name, in release, to measure.
/// `cargo test -p conary-core --release --lib -- --ignored --nocapture measure_on_a_real_sized_log`
#[test]
#[ignore = "builds a log of some 300 MB and times reading it: run by name to measure"]
fn measure_on_a_real_sized_log() {
    use std::time::Instant;
    let ops: u64 = std::env::var("FOLLOW_OPS").map_or(200_000, |n| n.parse().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let key = key();
    let public = key.verifying_key();
    {
        let lock = Lock::take(dir.path()).unwrap();
        save_anchor(&lock, None, "c0").unwrap();
    }
    let log = log_path(dir.path());
    let mut file = fs::File::create(&log).unwrap();
    let head = write_ops(&mut file, &key, None, 0, ops, 1450);
    drop(file);
    let size = fs::metadata(&log).unwrap().len();

    // A writer's open verifies every signature and marks what it verified,
    // as the ledger's writers keep it marked.
    let started = Instant::now();
    drop(Store::open(Lock::take(dir.path()).unwrap(), key.clone(), None).unwrap());
    let unmarked = started.elapsed();

    let started = Instant::now();
    let lines = lines_read();
    let mut reader = crate::reader::Reader::open(dir.path(), public).unwrap();
    let whole = (started.elapsed(), lines_read() - lines);

    let (follow, _) = Follow::start(dir.path(), &public).unwrap();
    let started = Instant::now();
    let mut opened = fs::File::open(&log).unwrap();
    assert!(prefix_matches(&mut opened, follow.len, &follow.hasher.finalize()).unwrap());
    let rehash = started.elapsed();

    // A small append: three ops.
    let mut file = fs::File::options().append(true).open(&log).unwrap();
    write_ops(&mut file, &key, head, ops, 3, 1450);
    drop(file);
    let appended = fs::metadata(&log).unwrap().len() - size;
    let started = Instant::now();
    let lines = lines_read();
    let ledger = reader.refresh().unwrap();
    let forward = (started.elapsed(), lines_read() - lines);
    assert_eq!(ledger.changes().count() as u64, ops + 3);
    eprintln!(
        "MEASURE log {} bytes, {ops} ops\n\
         MEASURE a writer's open, every signature verified (no mark yet): {unmarked:?}\n\
         MEASURE whole read, marked (Reader::open): {:?}, {} ops parsed, {size} bytes read\n\
         MEASURE prefix re-hash alone: {rehash:?} over {size} bytes\n\
         MEASURE forward refresh after 3 ops ({appended} bytes): {:?}, {} ops parsed, {size} bytes hashed + {appended} read",
        size, whole.0, whole.1, forward.0, forward.1
    );
}

/// A writer's running hash is always the hash of the file's first `len`
/// bytes as it holds them: after its open, its own appends, another
/// writer's, and a torn or unterminated last line mended, at its open or as
/// it catches up. A reader that follows on from it ([`Follow::from_log`])
/// starts from bytes the writer verified, never from the file read again.
#[test]
fn a_writers_running_hash_is_the_hash_of_what_it_read_and_wrote() {
    use crate::log::OpLog;
    let dir = tempfile::tempdir().unwrap();
    let log = log_path(dir.path());
    let in_step = |writer: &OpLog, what: &str| {
        let bytes = fs::read(&log).unwrap();
        assert_eq!(writer.len, bytes.len() as u64, "{what}: not at the end");
        assert_eq!(
            writer.hasher.finalize(),
            blake3::hash(&bytes),
            "{what}: the running hash isn't the file's"
        );
    };
    let open = || {
        OpLog::open(Lock::take(dir.path()).unwrap(), key(), None)
            .unwrap()
            .0
    };
    let append = |writer: &mut OpLog| {
        let change = ChangeId::new().unwrap();
        let (mut w, _) = writer.writer().unwrap();
        w.append(Body::Close { change }, 1).unwrap();
    };
    let catch_up = |writer: &mut OpLog| drop(writer.writer().unwrap());
    let strip_newline = || {
        let len = fs::metadata(&log).unwrap().len();
        fs::File::options()
            .write(true)
            .open(&log)
            .unwrap()
            .set_len(len - 1)
            .unwrap();
    };

    let mut a = open();
    in_step(&a, "opened empty");
    append(&mut a);
    append(&mut a);
    in_step(&a, "its own appends");
    let mut b = open();
    in_step(&b, "opened on another's ops");
    append(&mut b);
    catch_up(&mut a);
    in_step(&a, "another's append caught up");
    // A torn line: cut where it was torn.
    fs::File::options()
        .append(true)
        .open(&log)
        .unwrap()
        .write_all(b"{\"id\":\"ab")
        .unwrap();
    catch_up(&mut a);
    in_step(&a, "a torn line caught up");
    // A whole op with no newline: given its newline.
    append(&mut b);
    strip_newline();
    catch_up(&mut a);
    in_step(&a, "an unterminated line caught up");
    append(&mut a);
    in_step(&a, "its own append after a mend");
    // The same, at an open, once the writers before it are gone.
    drop((a, b));
    let mut c = open();
    append(&mut c);
    drop(c);
    strip_newline();
    assert!(!fs::read(&log).unwrap().ends_with(b"\n"));
    let c = open();
    in_step(&c, "an unterminated line mended at its open");
    let follow = Follow::from_log(c).unwrap();
    assert!(read(&follow, dir.path()).is_empty());
    assert_eq!(follow.ops(), 6);
}
