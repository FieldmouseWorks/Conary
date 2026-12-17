//! The anchor on GitHub over a log rotated into sealed segments: every move
//! on it found in the segment that seals its op.

use super::*;

/// Opens the ledger against the anchor, records `prs` without publishing,
/// and rotates.
fn rotate_after(dir: &Path, f: &Fake, prs: &[u64]) {
    let key = log::load_signing_key(&key_path(dir)).unwrap();
    let mut a = open(dir, key, f, REPO).unwrap();
    for &pr in prs {
        observe(&mut a.store, pr);
    }
    a.store.rotate().unwrap().unwrap();
}

#[test]
fn every_move_on_the_anchor_is_checked_across_rotations() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let f = Fake::default();
    let made = init(dir, &key_path(dir), &f, REPO).unwrap();
    for round in 0..4 {
        write(dir, &f, &[round * 3 + 1, round * 3 + 2]).unwrap();
        // The op the anchor names is sealed inside a segment, not at its end.
        let kept = (
            *f.moves.borrow(),
            std::fs::read(log::anchor_path(dir)).unwrap(),
        );
        rotate_after(dir, &f, &[round * 3 + 3]);
        // Rotating adds no op: the anchor, on GitHub and beside the log,
        // stays where it was.
        let now = (
            *f.moves.borrow(),
            std::fs::read(log::anchor_path(dir)).unwrap(),
        );
        assert_eq!(now, kept);
    }
    write(dir, &f, &[100]).unwrap();
    let head = remote(&f).anchor.unwrap();
    assert_eq!(head.seq, 13);
    let manifest = log::Manifest::load(dir, &made.key).unwrap().unwrap();
    assert_eq!(manifest.segments.len(), 4);

    assert_eq!(verify(dir, &made.key, &f, REPO).unwrap(), Some(head));
    let (tip, full) = verify_log(dir, &made.key, &f, REPO, true).unwrap();
    assert_eq!((tip, full.ops_read, full.segments), (Some(head), 13, 4));
    let (tip, fast) = verify_log(dir, &made.key, &f, REPO, false).unwrap();
    assert_eq!((tip, fast.ops_read, fast.head), (Some(head), 1, Some(head)));
    // Set up again, the ledger is recovered from the log, sealed and not.
    assert_eq!(
        init(dir, &key_path(dir), &f, REPO).unwrap().anchor,
        Some(head)
    );

    // The anchor's op sealed again, inside a segment: the next write's open
    // finds it there, and goes on from it.
    rotate_after(dir, &f, &[101]);
    write(dir, &f, &[102]).unwrap();
    assert_eq!(remote(&f).anchor.unwrap().seq, 15);

    // A segment gone: only a full verification reads it.
    let manifest = log::Manifest::load(dir, &made.key).unwrap().unwrap();
    std::fs::remove_file(dir.join(&manifest.segments[1].file)).unwrap();
    verify_log(dir, &made.key, &f, REPO, false).unwrap();
    assert!(verify(dir, &made.key, &f, REPO).is_err());
}
