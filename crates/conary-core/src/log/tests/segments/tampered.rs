//! A sealed segment, checkpoint or manifest changed: what notices, and
//! what's refused.

use super::*;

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
    // hash the segment as they read it and fail when it doesn't hash as
    // signed.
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
