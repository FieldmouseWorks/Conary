//! The ledger's own temporaries, left by a write stopped before its rename,
//! are swept as a writer takes the lock: an hour old, and nothing else.
use super::*;
use std::fs::FileTimes;
use std::time::{Duration, SystemTime};

#[test]
fn a_replacement_s_name_is_known_as_one_and_nothing_else_is() {
    let dir = tempfile::tempdir().unwrap();
    for tmp in [
        replacement(&dir.path().join(ANCHOR_FILE), 0x0123_4567_89ab_cdef),
        replacement(&dir.path().join(verified::MARK_FILE), 7),
        replacement(&public_path(&key_path(dir.path())), 8),
        key_replacement(&key_path(dir.path()), 9),
    ] {
        let name = tmp.file_name().unwrap().to_str().unwrap();
        assert!(is_replacement(name), "{name}");
    }
    for other in [
        "anchor",
        "anchor.new",
        ".0123456789abcdef.new",
        "anchor.0123456789ABCDEF.new",
        "anchor.0123456789abcde.new",
        "anchor.0123456789abcdef.new.bak",
        "backup.0123456789abcdef.new",
        "ops.jsonl.0123456789abcdef.new",
        "key.0123456789abcdef.new",
        "key.bak.0123456789abcdef.new",
        ".anchor.0123456789abcdef.new",
        "log",
        "lock",
    ] {
        assert!(!is_replacement(other), "{other}");
    }
}

#[test]
fn taking_the_lock_sweeps_the_ledgers_own_leftovers_an_hour_old() {
    let dir = tempfile::tempdir().unwrap();
    let old = [
        replacement(&dir.path().join(ANCHOR_FILE), 1),
        replacement(&dir.path().join(verified::MARK_FILE), 2),
        replacement(&public_path(&key_path(dir.path())), 3),
        key_replacement(&key_path(dir.path()), 4),
    ];
    let young = replacement(&dir.path().join(ANCHOR_FILE), 5);
    let theirs = dir.path().join("notes.0123456789abcdef.txt");
    let backup = dir.path().join("backup.0123456789abcdef.new");
    for path in old.iter().chain([&young, &theirs, &backup]) {
        fs::write(path, "x").unwrap();
    }
    let stale = SystemTime::now() - crate::leftover::STALE - Duration::from_secs(1);
    for path in old.iter().chain([&backup]) {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(stale))
            .unwrap();
    }
    drop(Lock::take(dir.path()).unwrap());
    for path in &old {
        assert!(!path.exists(), "the leftover stayed: {}", path.display());
    }
    // Its writer may be putting it in place right now.
    assert!(young.exists());
    assert!(theirs.exists());
    assert!(backup.exists(), "an unrelated .new file was swept");
}

/// A leftover this user can't remove (its directory read-only to it) stays,
/// and the lock is still taken: the sweep is only upkeep, and every ledger
/// write takes the lock.
#[test]
fn a_leftover_that_cant_be_removed_doesnt_keep_the_lock_from_being_taken() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    drop(Lock::take(dir.path()).unwrap());
    let stuck = replacement(&dir.path().join(ANCHOR_FILE), 6);
    fs::write(&stuck, "x").unwrap();
    File::options()
        .write(true)
        .open(&stuck)
        .unwrap()
        .set_times(
            FileTimes::new()
                .set_modified(SystemTime::now() - crate::leftover::STALE - Duration::from_secs(1)),
        )
        .unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
    // One who can write here anyway, root, removes it; anyone else can't.
    let privileged = fs::write(dir.path().join("probe"), "").is_ok();
    let taken = Lock::take(dir.path());
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    taken.unwrap();
    assert!(privileged || stuck.exists());
}
