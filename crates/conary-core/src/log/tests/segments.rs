//! Sealed segments, checkpoints and rotation: `log/rotate.rs`,
//! `log/segment.rs`, `log/checkpoint.rs`, `log/manifest.rs`.

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::key;
use crate::id::{ChangeId, OpId};
use crate::log::*;
use crate::op::{Actor, ActorKind, Body};
use crate::{Store, reader};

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

/// A ledger at `dir`, its anchor copy kept, rotating every `ops` ops.
fn ledger(dir: &Path, ops: usize) -> Store {
    let lock = Lock::take(dir).unwrap();
    save_anchor(&lock, None, "c0").unwrap();
    drop(lock);
    let mut store = Store::open(Lock::take(dir).unwrap(), key(), None).unwrap();
    store.set_rotation(Rotation {
        max_bytes: u64::MAX,
        max_ops: ops,
    });
    store
}

fn reopen(dir: &Path) -> Store {
    Store::open(Lock::take(dir).unwrap(), key(), None).unwrap()
}

/// Records the same op, at the same time, in every store.
fn both(stores: [&mut Store; 2], pr: u64, at: i64) {
    let body = observe(pr);
    for store in stores {
        store.record_at(body.clone(), at).unwrap();
    }
}

fn ids(ops: &[Op]) -> Vec<OpId> {
    ops.iter().map(|o| o.id).collect()
}

fn whole_ids(dir: &Path) -> Vec<OpId> {
    ids(&read(dir, &key().verifying_key(), None).unwrap())
}

fn state(dir: &Path) -> String {
    reader::read(dir, &key().verifying_key())
        .unwrap()
        .state_json()
}

/// The log at `dir` as one file: the segments its manifest names, in
/// order, decompressed, then the active log. What a rollback restores.
fn rolled_back(dir: &Path) -> Vec<u8> {
    let names: Vec<PathBuf> = Manifest::load(dir, &super::key().verifying_key())
        .unwrap()
        .map(|m| m.segments.iter().map(|s| dir.join(&s.file)).collect())
        .unwrap_or_default();
    let mut bytes = Vec::new();
    for name in names {
        zstd::Decoder::new(fs::File::open(name).unwrap())
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
    }
    bytes.extend(fs::read(dir.join("ops.jsonl")).unwrap_or_default());
    bytes
}

/// The files in the sealed directories the manifest doesn't name, sorted.
fn unnamed(dir: &Path) -> Vec<String> {
    let manifest = Manifest::load(dir, &super::key().verifying_key())
        .unwrap()
        .unwrap();
    let named: Vec<&str> = manifest
        .segments
        .iter()
        .map(|s| s.file.as_str())
        .chain(manifest.checkpoints.iter().map(|c| c.file.as_str()))
        .collect();
    let mut left: Vec<String> = sealed_files(dir)
        .into_keys()
        .filter(|name| !named.contains(&name.as_str()))
        .collect();
    left.sort();
    left
}

/// Every file in the sealed directories, which must be ones the manifest
/// names.
fn assert_only_named(dir: &Path) {
    assert_eq!(unnamed(dir), Vec::<String>::new(), "left behind");
}

/// Every file in the sealed directories, by name, with its bytes.
fn sealed_files(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    for sub in ["segments", "checkpoints"] {
        let Ok(entries) = fs::read_dir(dir.join(sub)) else {
            continue;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let name = format!("{sub}/{}", entry.file_name().to_str().unwrap());
            files.insert(name, fs::read(entry.path()).unwrap());
        }
    }
    files
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[test]
fn the_segments_then_the_active_log_are_the_log_byte_for_byte() {
    let (rotated, whole) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = ledger(rotated.path(), 3);
    let mut b = ledger(whole.path(), usize::MAX);
    for pr in 1..=10 {
        both([&mut a, &mut b], pr, 1000 + pr as i64);
    }
    let manifest = Manifest::load(rotated.path(), &super::key().verifying_key())
        .unwrap()
        .unwrap();
    let spans: Vec<_> = manifest
        .segments
        .iter()
        .map(|s| (s.first_seq, s.last_seq))
        .collect();
    assert_eq!(spans, [(1, 3), (4, 6), (7, 9)]);
    assert!(
        Manifest::load(whole.path(), &super::key().verifying_key())
            .unwrap()
            .is_none()
    );
    let monolith = fs::read(whole.path().join("ops.jsonl")).unwrap();
    assert_eq!(rolled_back(rotated.path()), monolith);

    let ops = read(whole.path(), &key().verifying_key(), None).unwrap();
    let mut prev = None;
    for (s, c) in manifest.segments.iter().zip(&manifest.checkpoints) {
        assert_eq!(
            s.file,
            format!(
                "segments/ops-{:012}-{:012}.jsonl.zst",
                s.first_seq, s.last_seq
            )
        );
        assert_eq!(
            c.file,
            format!("checkpoints/ckpt-{:012}.json.zst", s.last_seq)
        );
        assert_eq!(s.first_op_id, ops[s.first_seq - 1].id);
        assert_eq!(s.last_op_id, ops[s.last_seq - 1].id);
        assert_eq!(
            (s.min_at, s.max_at),
            (1000 + s.first_seq as i64, 1000 + s.last_seq as i64)
        );
        assert_eq!(c.header.seq, s.last_seq);
        assert_eq!(c.header.head_op_id, s.last_op_id);
        assert_eq!(c.header.segment_blake3, s.blake3);
        assert_eq!(c.header.prev_checkpoint, prev);
        prev = Some(s.last_seq);
        assert_eq!(mode(&rotated.path().join(&s.file)), 0o644);
        assert_eq!(mode(&rotated.path().join(&c.file)), 0o644);
    }
    assert_eq!(mode(&rotated.path().join("segments")), 0o755);
    assert_eq!(mode(&rotated.path().join("checkpoints")), 0o755);
    assert_eq!(mode(&rotated.path().join("manifest.json")), 0o644);

    // Every read sees the one log.
    assert_eq!(whole_ids(rotated.path()), ids(&ops));
    assert_eq!(
        ids(&read_marked(rotated.path(), &key().verifying_key(), None).unwrap()),
        ids(&ops)
    );
    assert_eq!(state(rotated.path()), state(whole.path()));
    assert_eq!(a.ledger().state_json(), state(whole.path()));
    assert_eq!(a.head(), b.head());

    // A rollback: the monolith put back, with nothing sealed beside it, is
    // the same ledger, and a writer goes on from it.
    let restored = tempfile::tempdir().unwrap();
    fs::copy(
        rotated.path().join("anchor"),
        restored.path().join("anchor"),
    )
    .unwrap();
    fs::write(
        restored.path().join("ops.jsonl"),
        rolled_back(rotated.path()),
    )
    .unwrap();
    assert_eq!(state(restored.path()), state(whole.path()));
    let mut c = reopen(restored.path());
    both([&mut b, &mut c], 11, 2000);
    assert_eq!(
        fs::read(restored.path().join("ops.jsonl")).unwrap(),
        fs::read(whole.path().join("ops.jsonl")).unwrap()
    );
}

/// Who writes first after a rotation stopped.
#[derive(Debug, Clone, Copy)]
enum Next {
    /// The writer it stopped, going on.
    Same,
    /// A writer that starts after it, the one that stopped gone, as after
    /// a crash.
    Fresh,
    /// A writer that was already open before it stopped.
    Other,
}

#[test]
fn a_rotation_stopped_at_any_step_loses_and_repeats_nothing() {
    let steps = [
        RotationStep::Sealed,
        RotationStep::Checkpointed,
        RotationStep::Committed,
        RotationStep::Unmarked,
    ];
    for step in steps {
        for next in [Next::Same, Next::Fresh, Next::Other] {
            stopped_at(step, next);
        }
    }
}

fn stopped_at(step: RotationStep, next: Next) {
    let case = format!("{step:?}, {next:?}");
    let (rotated, whole) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (dir, mono) = (rotated.path(), whole.path());
    let mut a = ledger(dir, usize::MAX);
    let mut b = ledger(mono, usize::MAX);
    for pr in 1..=4 {
        both([&mut a, &mut b], pr, pr as i64);
    }
    a.rotate().unwrap().unwrap();
    both([&mut a, &mut b], 5, 5);
    // Its head is op 5, inside the segment the stopped rotation seals.
    let other = reopen(dir);
    for pr in 6..=8 {
        both([&mut a, &mut b], pr, pr as i64);
    }
    a.crash_rotation_at(step);
    assert!(a.rotate().is_err(), "{case}");

    // Readers, holding no lock, see the one log before any writer
    // finishes it.
    assert_eq!(whole_ids(dir), whole_ids(mono), "{case}");
    assert_eq!(
        ids(&read_marked(dir, &key().verifying_key(), None).unwrap()),
        whole_ids(mono),
        "{case}"
    );
    assert_eq!(state(dir), state(mono), "{case}");
    let (follow, _) = Follow::start(dir, &key().verifying_key()).unwrap();
    assert_eq!(follow.ops(), 8, "{case}");
    let head = b.head();
    assert_eq!(
        verify(dir, &key().verifying_key(), head.as_slice(), true)
            .unwrap()
            .head,
        head,
        "{case}"
    );

    let mut first = match next {
        Next::Same => a,
        Next::Fresh => {
            drop(a);
            reopen(dir)
        }
        Next::Other => {
            drop(a);
            other
        }
    };
    both([&mut first, &mut b], 9, 9);
    assert_eq!(first.ledger().state_json(), state(mono), "{case}");
    assert_eq!(first.head(), b.head(), "{case}");
    // Opening again changes nothing more.
    let mut again = reopen(dir);
    let mut twice = reopen(dir);
    both([&mut again, &mut b], 10, 10);
    again.rotate().unwrap().unwrap();
    // What a rotation that never committed sealed is kept, never removed.
    let left: &[&str] = match step {
        RotationStep::Sealed => &["segments/ops-000000000005-000000000008.jsonl.zst"],
        RotationStep::Checkpointed => &[
            "checkpoints/ckpt-000000000008.json.zst",
            "segments/ops-000000000005-000000000008.jsonl.zst",
        ],
        _ => &[],
    };
    assert_eq!(unnamed(dir), left, "{case}");
    both([&mut twice, &mut b], 11, 11);
    assert_eq!(twice.ledger().state_json(), state(mono), "{case}");
    assert_eq!(
        rolled_back(dir),
        fs::read(mono.join("ops.jsonl")).unwrap(),
        "{case}"
    );
    assert_eq!(whole_ids(dir), whole_ids(mono), "{case}");
}

#[test]
fn a_read_a_rotation_overtakes_reads_again() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let key = key().verifying_key();
    let mut seen = 0;
    let mut overtaken = |dir: &Path| {
        seen += 1;
        let mut store = reopen(dir);
        store.record(observe(seen)).unwrap();
        let lock = Lock::take(dir).unwrap();
        save_anchor(&lock, store.head(), &format!("c{seen}")).unwrap();
        drop(lock);
        let want = store.ledger().state_json();
        crate::log::active::tests::between_open_and_stream(move || {
            store.rotate().unwrap().unwrap();
        });
        (seen as usize, want)
    };
    ledger(dir, usize::MAX);

    let fired = || !crate::log::active::tests::pending();

    let (n, want) = overtaken(dir);
    assert_eq!(state(dir), want);
    assert_eq!(n, 1);
    assert!(fired());
    let (n, _) = overtaken(dir);
    assert_eq!(read(dir, &key, load_anchor(dir).unwrap()).unwrap().len(), n);
    assert!(fired());
    let (n, _) = overtaken(dir);
    assert_eq!(
        read_marked(dir, &key, load_anchor(dir).unwrap())
            .unwrap()
            .len(),
        n
    );
    assert!(fired());
    let (_, want) = overtaken(dir);
    assert_eq!(
        reader::read_at(dir, &key, i64::MAX).unwrap().state_json(),
        want
    );
    assert!(fired());
    let (n, _) = overtaken(dir);
    let anchor = load_anchor(dir).unwrap();
    let verified = verify(dir, &key, anchor.as_slice(), false).unwrap();
    assert_eq!(
        (verified.head.map(|h| h.seq), verified.head),
        (Some(n), anchor)
    );
    assert!(fired());
    let (n, want) = overtaken(dir);
    let (follow, ledger) = reader::whole(dir, &key).unwrap();
    assert_eq!((follow.ops(), ledger.state_json()), (n, want));
    assert!(fired());

    // The index: built cold, then caught up across a rotation it hadn't
    // seen, each with another overtaking its read. Every op, once.
    let prs = |index: &crate::index::LedgerIndex| {
        let mut prs: Vec<u64> = index
            .changes_in(None)
            .unwrap()
            .iter()
            .map(|c| c.pr)
            .collect();
        prs.sort_unstable();
        prs
    };
    let at = tempfile::tempdir().unwrap();
    let (n, _) = overtaken(dir);
    let index = crate::index::LedgerIndex::open(dir, at.path(), key).unwrap();
    assert!(fired());
    assert_eq!(prs(&index), (1..=n as u64).collect::<Vec<_>>());
    overtaken(dir);
    state(dir);
    assert!(fired());
    let (n, _) = overtaken(dir);
    index.refresh().unwrap();
    assert!(fired());
    assert_eq!(prs(&index), (1..=n as u64).collect::<Vec<_>>());
}

#[test]
fn a_writer_cut_off_after_the_commit_is_finished_by_the_next() {
    let (rotated, whole) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (dir, mono) = (rotated.path(), whole.path());
    let mut a = ledger(dir, usize::MAX);
    let mut b = ledger(mono, usize::MAX);
    for pr in 1..=3 {
        both([&mut a, &mut b], pr, pr as i64);
    }
    a.crash_rotation_at(RotationStep::Committed);
    assert!(a.rotate().is_err());
    drop(a);
    // A first rotation: the active log's first op has no parent at all.
    assert!(!fs::read(dir.join("ops.jsonl")).unwrap().is_empty());
    assert_eq!(state(dir), state(mono));
    let mut again = reopen(dir);
    assert!(fs::read(dir.join("ops.jsonl")).unwrap().is_empty());
    assert!(!dir.join("verified").exists());
    both([&mut again, &mut b], 4, 4);
    assert_eq!(rolled_back(dir), fs::read(mono.join("ops.jsonl")).unwrap());
}

#[test]
fn a_rotation_sweeps_what_it_staged_and_never_seals_over_a_sealed_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = ledger(dir.path(), usize::MAX);
    a.record(observe(1)).unwrap();
    a.rotate().unwrap().unwrap();
    a.record(observe(2)).unwrap();
    let staged = dir
        .path()
        .join("segments/.ops-000000000002-000000000002.jsonl.zst.0123456789abcdef.new");
    let orphan = dir.path().join("checkpoints/ckpt-000000000002.json.zst");
    let kept = dir.path().join("segments/notes.txt");
    for path in [&staged, &orphan, &kept] {
        fs::File::create(path).unwrap().write_all(b"x").unwrap();
    }
    // A file is where the new checkpoint goes, holding other bytes: it's
    // kept, and the rotation refused before its commit.
    let refused = a.rotate().unwrap_err();
    assert!(
        matches!(&refused, crate::store::StoreError::Log(LogError::Sealed { what, .. })
            if what == "checkpoints/ckpt-000000000002.json.zst"),
        "{refused}"
    );
    assert_eq!(fs::read(&orphan).unwrap(), b"x");
    assert!(!staged.exists());
    assert!(kept.exists(), "only what a rotation stages is swept");
    // Taken away by hand, the rotation goes ahead, keeping the segment the
    // refused one sealed: it holds the same ops.
    fs::remove_file(&orphan).unwrap();
    a.rotate().unwrap().unwrap();
    checkpoint_ledger(dir.path());
    fs::remove_file(&kept).unwrap();
    assert_only_named(dir.path());
}

#[test]
fn a_rotation_done_again_keeps_what_a_stopped_one_sealed() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let mut a = ledger(dir, usize::MAX);
    for pr in 1..=3 {
        a.record(observe(pr)).unwrap();
    }
    a.crash_rotation_at(RotationStep::Checkpointed);
    assert!(a.rotate().is_err());
    let left = sealed_files(dir);
    assert_eq!(left.len(), 2);
    a.rotate().unwrap().unwrap();
    assert_eq!(sealed_files(dir), left, "sealed again, the same bytes");
    assert_only_named(dir);
    assert_eq!(state(dir), a.ledger().state_json());
}

#[test]
fn a_log_whose_manifest_is_missing_or_older_is_refused_and_keeps_its_sealed_files() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let mut a = ledger(dir, usize::MAX);
    for pr in 1..=2 {
        a.record(observe(pr)).unwrap();
    }
    a.rotate().unwrap().unwrap();
    let older = fs::read(dir.join("manifest.json")).unwrap();
    for pr in 3..=4 {
        a.record(observe(pr)).unwrap();
    }
    a.rotate().unwrap().unwrap();
    drop(a);
    assert!(fs::read(dir.join("ops.jsonl")).unwrap().is_empty());
    let sealed = sealed_files(dir);
    assert_eq!(sealed.len(), 4);

    let key = key().verifying_key();
    let refused = |case: &str| {
        let opened = Store::open(Lock::take(dir).unwrap(), super::key(), None).err();
        assert!(
            matches!(
                &opened,
                Some(crate::store::StoreError::Log(LogError::Sealed { .. }))
            ),
            "{case}: {opened:?}"
        );
        assert!(reader::read(dir, &key).is_err(), "{case}");
        assert!(verify(dir, &key, &[], true).is_err(), "{case}");
        assert_eq!(sealed_files(dir), sealed, "{case}: a sealed file went");
    };
    // Committed, the active log cut, then the manifest gone: the segments
    // hold the only copy of every op.
    fs::remove_file(dir.join("manifest.json")).unwrap();
    refused("missing");
    // The first rotation's manifest put back: the second's files hold ops
    // nothing else does.
    fs::write(dir.join("manifest.json"), &older).unwrap();
    refused("older");
}

/// The newest checkpoint's ledger, verified.
fn checkpoint_ledger(dir: &Path) -> String {
    let manifest = Manifest::load(dir, &super::key().verifying_key()).unwrap();
    Origin::new(dir, &key().verifying_key(), manifest.as_ref())
        .ledger()
        .unwrap()
        .state_json()
}

#[test]
fn a_checkpoint_holds_the_ledger_at_its_op() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = ledger(dir.path(), usize::MAX);
    for pr in 1..=5 {
        a.record(observe(pr)).unwrap();
    }
    let at_five = a.ledger().state_json();
    a.rotate().unwrap().unwrap();
    assert_eq!(checkpoint_ledger(dir.path()), at_five);
    a.record(observe(6)).unwrap();
    assert_eq!(checkpoint_ledger(dir.path()), at_five);
    assert_ne!(state(dir.path()), at_five);
    // Nothing to seal, nothing sealed.
    a.rotate().unwrap().unwrap();
    assert!(a.rotate().unwrap().is_none());
    assert_eq!(
        Manifest::load(dir.path(), &super::key().verifying_key())
            .unwrap()
            .unwrap()
            .segments
            .len(),
        2
    );
}

#[test]
fn another_writer_catches_up_across_a_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let mut a = ledger(dir, usize::MAX);
    let mut b = reopen(dir);
    a.record(observe(1)).unwrap();
    b.record(observe(2)).unwrap();
    a.record(observe(3)).unwrap();
    a.record(observe(4)).unwrap();
    a.rotate().unwrap().unwrap();
    a.record(observe(5)).unwrap();
    // B's head, 2, is inside the segment: 3 and 4 are read from it, 5 from
    // the active log.
    b.record(observe(6)).unwrap();
    assert_eq!(b.head().unwrap().seq, 6);
    assert_eq!(b.ledger().state_json(), state(dir));
    // A's head, 5, is the first op of the next segment.
    b.rotate().unwrap().unwrap();
    a.record(observe(7)).unwrap();
    assert_eq!(a.ledger().state_json(), state(dir));
    // C's head is the last op sealed, exactly.
    let mut c = reopen(dir);
    a.rotate().unwrap().unwrap();
    c.record(observe(8)).unwrap();
    assert_eq!(c.ledger().state_json(), state(dir));
    assert_eq!(c.head().unwrap().seq, 8);
    assert_eq!(whole_ids(dir).len(), 8);
}

#[test]
fn a_reader_follows_the_log_across_a_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let mut a = ledger(dir, 2);
    let mut r = reader::Reader::open(dir, key().verifying_key()).unwrap();
    for pr in 1..=7 {
        a.record(observe(pr)).unwrap();
        assert_eq!(r.refresh().unwrap().state_json(), state(dir), "{pr}");
    }
    assert_eq!(
        Manifest::load(dir, &super::key().verifying_key())
            .unwrap()
            .unwrap()
            .segments
            .len(),
        3
    );
}

#[test]
fn a_read_at_a_time_starts_from_the_checkpoint_before_it() {
    let (rotated, whole) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = ledger(rotated.path(), 2);
    let mut b = ledger(whole.path(), usize::MAX);
    // A clock that stepped back, twice.
    let ats = [100, 300, 200, 400, 150, 500, 600, 50, 700, 800];
    for (pr, at) in ats.iter().enumerate() {
        both([&mut a, &mut b], pr as u64 + 1, *at);
    }
    let key = key().verifying_key();
    for at in [
        0,
        50,
        99,
        100,
        150,
        199,
        200,
        250,
        300,
        399,
        400,
        450,
        500,
        599,
        600,
        650,
        700,
        750,
        800,
        i64::MAX,
    ] {
        assert_eq!(
            reader::read_at(rotated.path(), &key, at)
                .unwrap()
                .state_json(),
            reader::read_at(whole.path(), &key, at)
                .unwrap()
                .state_json(),
            "at {at}"
        );
    }
    // The latest time reads only the active log's ops, from the newest
    // checkpoint.
    a.rotate().unwrap().unwrap();
    let before = lines_read();
    reader::read_at(rotated.path(), &key, i64::MAX).unwrap();
    assert_eq!(lines_read() - before, 0);
    a.record_at(observe(11), 900).unwrap();
    let before = lines_read();
    reader::read_at(rotated.path(), &key, i64::MAX).unwrap();
    assert_eq!(lines_read() - before, 1);
}

#[test]
fn an_anchor_before_the_active_log_is_found_in_its_segment() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let mut a = ledger(dir, 3);
    for pr in 1..=7 {
        a.record(observe(pr)).unwrap();
    }
    let ops = read(dir, &key().verifying_key(), None).unwrap();
    for seq in [1, 2, 3, 5, 6, 7] {
        let anchor = Anchor {
            seq,
            op: ops[seq - 1].id,
        };
        let store = Store::open(Lock::take(dir).unwrap(), key(), Some(anchor));
        assert!(store.is_ok(), "{seq}");
        read(dir, &key().verifying_key(), Some(anchor)).unwrap();
        verify(dir, &key().verifying_key(), &[anchor], false).unwrap();
        verify(dir, &key().verifying_key(), &[anchor], true).unwrap();
        let wrong = Anchor {
            seq,
            op: ops[seq % 7].id,
        };
        assert!(
            Store::open(Lock::take(dir).unwrap(), key(), Some(wrong)).is_err(),
            "{seq}"
        );
        assert!(
            verify(dir, &key().verifying_key(), &[wrong], false).is_err(),
            "{seq}"
        );
        assert!(
            verify(dir, &key().verifying_key(), &[wrong], true).is_err(),
            "{seq}"
        );
    }
    // The anchor copy beside the log, in a segment, is checked by readers.
    let lock = Lock::take(dir).unwrap();
    save_anchor(
        &lock,
        Some(Anchor {
            seq: 2,
            op: ops[1].id,
        }),
        "c1",
    )
    .unwrap();
    drop(lock);
    assert_eq!(state(dir), a.ledger().state_json());
    let lock = Lock::take(dir).unwrap();
    save_anchor(
        &lock,
        Some(Anchor {
            seq: 2,
            op: ops[2].id,
        }),
        "c1",
    )
    .unwrap();
    drop(lock);
    assert!(reader::read(dir, &key().verifying_key()).is_err());
}

/// Rewrites the segment or checkpoint at `file` with its bytes changed by
/// `edit`, compressed again.
fn tamper(dir: &Path, file: &str, edit: impl FnOnce(&mut Vec<u8>)) {
    let path = dir.join(file);
    let mut bytes = Vec::new();
    zstd::Decoder::new(fs::File::open(&path).unwrap())
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    edit(&mut bytes);
    fs::write(&path, zstd::encode_all(bytes.as_slice(), 3).unwrap()).unwrap();
}

fn replace_first(bytes: &mut Vec<u8>, from: &str, to: &str) {
    let text = String::from_utf8(bytes.clone()).unwrap();
    assert!(text.contains(from), "{from}");
    *bytes = text.replacen(from, to, 1).into_bytes();
}

#[test]
fn verification_finds_what_was_changed() {
    let fresh = || {
        let dir = tempfile::tempdir().unwrap();
        let mut a = ledger(dir.path(), 3);
        for pr in 1..=8 {
            a.record(observe(pr)).unwrap();
        }
        let head = a.head();
        (dir, head)
    };
    let key = key().verifying_key();
    let (dir, head) = fresh();
    let fast = verify(dir.path(), &key, head.as_slice(), false).unwrap();
    assert_eq!((fast.segments, fast.ops_read, fast.head), (2, 2, head));
    let full = verify(dir.path(), &key, head.as_slice(), true).unwrap();
    assert_eq!((full.segments, full.ops_read, full.head), (2, 8, head));

    // An op in a segment edited: a full verification reads it; a fast one
    // trusts what the checkpoint signed, and the readers that trust it
    // hash the segment before they read it.
    let manifest = Manifest::load(dir.path(), &super::key().verifying_key())
        .unwrap()
        .unwrap();
    tamper(dir.path(), &manifest.segments[0].file, |b| {
        replace_first(b, "\"pr\":2", "\"pr\":9")
    });
    assert!(verify(dir.path(), &key, head.as_slice(), true).is_err());
    verify(dir.path(), &key, head.as_slice(), false).unwrap();
    assert!(read_marked(dir.path(), &key, None).is_err());
    assert!(read(dir.path(), &key, None).is_err());

    // A checkpoint's state edited.
    let (dir, head) = fresh();
    let manifest = Manifest::load(dir.path(), &super::key().verifying_key())
        .unwrap()
        .unwrap();
    tamper(dir.path(), &manifest.checkpoints[1].file, |b| {
        replace_first(b, "\"pr\":4", "\"pr\":9")
    });
    assert!(verify(dir.path(), &key, head.as_slice(), false).is_err());
    assert!(verify(dir.path(), &key, head.as_slice(), true).is_err());
    assert!(reader::read(dir.path(), &key).is_err());
    // An older one's: only a full verification reads it.
    let (dir, head) = fresh();
    let manifest = Manifest::load(dir.path(), &super::key().verifying_key())
        .unwrap()
        .unwrap();
    tamper(dir.path(), &manifest.checkpoints[0].file, |b| {
        replace_first(b, "\"pr\":1", "\"pr\":9")
    });
    verify(dir.path(), &key, head.as_slice(), false).unwrap();
    assert!(verify(dir.path(), &key, head.as_slice(), true).is_err());

    // The manifest's hash of a segment rewritten to the edited bytes': the
    // checkpoint signed the old one.
    let (dir, head) = fresh();
    let path = dir.path().join("manifest.json");
    let text = fs::read_to_string(&path).unwrap();
    let manifest: Manifest = serde_json::from_str(&text).unwrap();
    let edited = text.replacen(&manifest.segments[0].blake3, &"0".repeat(64), 1);
    fs::write(&path, edited).unwrap();
    assert!(verify(dir.path(), &key, head.as_slice(), false).is_err());
    assert!(verify(dir.path(), &key, head.as_slice(), true).is_err());

    // A segment gone.
    let (dir, head) = fresh();
    let manifest = Manifest::load(dir.path(), &super::key().verifying_key())
        .unwrap()
        .unwrap();
    fs::remove_file(dir.path().join(&manifest.segments[1].file)).unwrap();
    verify(dir.path(), &key, head.as_slice(), false).unwrap();
    assert!(verify(dir.path(), &key, head.as_slice(), true).is_err());

    // The active log cut back to before the anchor.
    let (dir, head) = fresh();
    let log = dir.path().join("ops.jsonl");
    let text = fs::read_to_string(&log).unwrap();
    fs::write(&log, &text[..text.trim_end().rfind('\n').unwrap() + 1]).unwrap();
    assert!(verify(dir.path(), &key, head.as_slice(), false).is_err());
    assert!(verify(dir.path(), &key, head.as_slice(), true).is_err());
}

#[test]
fn a_read_only_copy_of_a_rotated_ledger_reads() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = ledger(dir.path(), 3);
    for pr in 1..=8 {
        a.record_at(observe(pr), pr as i64).unwrap();
    }
    let copy = tempfile::tempdir().unwrap();
    let copied = copy.path().join("ledger");
    fs::create_dir(&copied).unwrap();
    for sub in ["", "segments", "checkpoints"] {
        fs::create_dir_all(copied.join(sub)).unwrap();
        for entry in fs::read_dir(dir.path().join(sub)).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() && entry.file_name() != "key" {
                fs::copy(entry.path(), copied.join(sub).join(entry.file_name())).unwrap();
            }
        }
    }
    for sub in ["segments", "checkpoints", ""] {
        fs::set_permissions(copied.join(sub), fs::Permissions::from_mode(0o555)).unwrap();
    }
    let key = key().verifying_key();
    let read_back = reader::read(&copied, &key).unwrap();
    assert_eq!(read_back.state_json(), a.ledger().state_json());
    assert_eq!(
        reader::read_at(&copied, &key, 4).unwrap().state_json(),
        reader::read_at(dir.path(), &key, 4).unwrap().state_json()
    );
    verify(&copied, &key, a.head().as_slice(), true).unwrap();
    assert_eq!(whole_ids(&copied), whole_ids(dir.path()));
    for sub in ["segments", "checkpoints", ""] {
        fs::set_permissions(copied.join(sub), fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn checkpoint_by_goes_by_the_latest_time_up_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = ledger(dir.path(), 2);
    for (pr, at) in [
        (1, 10),
        (2, 50),
        (3, 20),
        (4, 30),
        (5, 60),
        (6, 70),
        (7, 80),
    ] {
        a.record_at(observe(pr), at).unwrap();
    }
    let manifest = Manifest::load(dir.path(), &super::key().verifying_key())
        .unwrap()
        .unwrap();
    let by = |at| manifest.checkpoint_by(at).map(|c| c.header.seq);
    assert_eq!(by(9), None);
    assert_eq!(by(49), None);
    // The second segment's ops are at 20 and 30, but the first's at 50.
    assert_eq!(by(50), Some(4));
    assert_eq!(by(69), Some(4));
    assert_eq!(by(70), Some(6));
}

/// A ledger whose last rotation committed but stopped before it cut the
/// active log.
fn uncut() -> (tempfile::TempDir, Manifest) {
    let dir = tempfile::tempdir().unwrap();
    let mut a = ledger(dir.path(), usize::MAX);
    for pr in 1..=3 {
        a.record(observe(pr)).unwrap();
    }
    a.rotate().unwrap().unwrap();
    for pr in 4..=6 {
        a.record(observe(pr)).unwrap();
    }
    a.crash_rotation_at(RotationStep::Committed);
    assert!(a.rotate().is_err());
    let manifest = Manifest::load(dir.path(), &super::key().verifying_key())
        .unwrap()
        .unwrap();
    (dir, manifest)
}

#[test]
fn an_uncut_active_log_is_cut_only_beside_the_segment_holding_it() {
    // Its segment gone: cutting would lose the ops.
    let (dir, manifest) = uncut();
    let active = fs::read(dir.path().join("ops.jsonl")).unwrap();
    fs::remove_file(dir.path().join(&manifest.segments[1].file)).unwrap();
    assert!(Store::open(Lock::take(dir.path()).unwrap(), key(), None).is_err());
    assert_eq!(fs::read(dir.path().join("ops.jsonl")).unwrap(), active);

    // Its segment damaged.
    let (dir, manifest) = uncut();
    tamper(dir.path(), &manifest.segments[1].file, |b| {
        replace_first(b, "\"pr\":5", "\"pr\":9")
    });
    assert!(Store::open(Lock::take(dir.path()).unwrap(), key(), None).is_err());
    assert!(!fs::read(dir.path().join("ops.jsonl")).unwrap().is_empty());

    // An op after the ones sealed, as a writer that knows nothing of
    // segments would append.
    let (dir, _) = uncut();
    let log = dir.path().join("ops.jsonl");
    let mut whole = fs::read(&log).unwrap();
    let last = whole[..whole.len() - 1]
        .iter()
        .rposition(|&b| b == b'\n')
        .unwrap();
    let line = whole[last + 1..].to_vec();
    whole.extend(line);
    fs::write(&log, &whole).unwrap();
    assert!(Store::open(Lock::take(dir.path()).unwrap(), key(), None).is_err());
    assert_eq!(fs::read(&log).unwrap(), whole);

    // As it was left: cut, and nothing lost.
    let (dir, _) = uncut();
    let store = Store::open(Lock::take(dir.path()).unwrap(), key(), None).unwrap();
    assert!(fs::read(dir.path().join("ops.jsonl")).unwrap().is_empty());
    assert_eq!(store.head().unwrap().seq, 6);
    assert_eq!(whole_ids(dir.path()).len(), 6);
}

#[test]
fn a_manifest_whose_times_were_changed_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = ledger(dir.path(), 2);
    for (pr, at) in [(1, 10), (2, 20), (3, 30), (4, 40), (5, 50)] {
        a.record_at(observe(pr), at).unwrap();
    }
    let path = dir.path().join("manifest.json");
    let text = fs::read_to_string(&path).unwrap();
    // The first segment's latest time put back: a read at 15 would start
    // from its checkpoint.
    let edited = text.replacen("\"max_at\": 20", "\"max_at\": 15", 1);
    assert_ne!(edited, text);
    fs::write(&path, edited).unwrap();
    assert!(Manifest::load(dir.path(), &super::key().verifying_key()).is_err());
    assert!(reader::read_at(dir.path(), &key().verifying_key(), 15).is_err());
}

/// Two ops sealed in one rotation, in a log at `dir` under `signing`: the
/// manifest's one segment entry and checkpoint, as JSON.
fn sealed_elsewhere(dir: &Path, signing: ed25519_dalek::SigningKey) -> serde_json::Value {
    let lock = Lock::take(dir).unwrap();
    save_anchor(&lock, None, "c0").unwrap();
    drop(lock);
    let mut store = Store::open(Lock::take(dir).unwrap(), signing, None).unwrap();
    for pr in [100, 101] {
        store.record(observe(pr)).unwrap();
    }
    store.rotate().unwrap().unwrap();
    serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap()
}

#[test]
fn an_older_checkpoint_edited_or_from_another_log_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let mut a = ledger(dir, usize::MAX);
    for pr in 1..=6 {
        a.record(observe(pr)).unwrap();
        if pr % 2 == 0 {
            a.rotate().unwrap().unwrap();
        }
    }
    drop(a);
    let key = key().verifying_key();
    let real: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let head = |m: &serde_json::Value| -> OpId {
        serde_json::from_value(m["checkpoints"][0]["head_op_id"].clone()).unwrap()
    };
    // The oldest checkpoint's op, the end of its segment: an anchor there is
    // taken from the manifest without reading the segment.
    let genuine = Anchor {
        seq: 2,
        op: head(&real),
    };
    Store::open(Lock::take(dir).unwrap(), super::key(), Some(genuine)).unwrap();
    verify(dir, &key, &[genuine], false).unwrap();

    let same_key = tempfile::tempdir().unwrap();
    let same_key = sealed_elsewhere(same_key.path(), super::key());
    let other_key = tempfile::tempdir().unwrap();
    let other_key = sealed_elsewhere(
        other_key.path(),
        ed25519_dalek::SigningKey::from_bytes(&[9; 32]),
    );
    let mut edited = real.clone();
    let outside = head(&same_key);
    for at in ["/segments/0/last_op_id", "/checkpoints/0/head_op_id"] {
        *edited.pointer_mut(at).unwrap() = serde_json::to_value(outside).unwrap();
    }
    let spliced = |from: &serde_json::Value| {
        let mut m = real.clone();
        m["segments"][0] = from["segments"][0].clone();
        m["checkpoints"][0] = from["checkpoints"][0].clone();
        m
    };
    for (case, manifest, claimed) in [
        ("its head edited", edited, outside),
        (
            "signed by another key",
            spliced(&other_key),
            head(&other_key),
        ),
        (
            "signed by this key, in another log",
            spliced(&same_key),
            outside,
        ),
    ] {
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let claimed = Anchor {
            seq: 2,
            op: claimed,
        };
        assert!(
            Store::open(Lock::take(dir).unwrap(), super::key(), Some(claimed)).is_err(),
            "{case}: the anchor was taken"
        );
        assert!(
            verify(dir, &key, &[claimed], false).is_err(),
            "{case}: the anchor was taken"
        );
        assert!(Manifest::load(dir, &key).is_err(), "{case}");
    }
}
