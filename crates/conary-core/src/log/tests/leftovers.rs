//! The ledger's own temporaries, left by a write stopped before its rename,
//! are swept as a writer takes the lock: an hour old, and nothing else.
use super::*;
use std::fs::FileTimes;
use std::time::{Duration, SystemTime};

#[test]
fn a_replacement_s_name_is_known_as_one_and_nothing_else_is() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = replacement(&dir.path().join(ANCHOR_FILE), &[0xab; 8]);
    let name = Path::new(&tmp).file_name().unwrap().to_str().unwrap();
    assert!(is_replacement(name), "{name}");
    let tmp = replacement(&public_path(&key_path(dir.path())), &[7; 8]);
    let name = Path::new(&tmp).file_name().unwrap().to_str().unwrap();
    assert!(is_replacement(name), "{name}");
    for other in [
        "anchor",
        "anchor.new",
        ".0123456789abcdef.new",
        "anchor.0123456789ABCDEF.new",
        "anchor.0123456789abcde.new",
        "anchor.0123456789abcdef.new.bak",
        "log",
        "lock",
    ] {
        assert!(!is_replacement(other), "{other}");
    }
}

#[test]
fn taking_the_lock_sweeps_the_ledgers_own_leftovers_an_hour_old() {
    let dir = tempfile::tempdir().unwrap();
    let old = replacement(&dir.path().join(ANCHOR_FILE), &[1; 8]);
    let new = replacement(&dir.path().join(ANCHOR_FILE), &[2; 8]);
    let theirs = dir.path().join("notes.0123456789abcdef.txt");
    for path in [Path::new(&old), Path::new(&new), &theirs] {
        fs::write(path, "x").unwrap();
    }
    File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_times(
            FileTimes::new()
                .set_modified(SystemTime::now() - crate::leftover::STALE - Duration::from_secs(1)),
        )
        .unwrap();
    drop(Lock::take(dir.path()).unwrap());
    assert!(!Path::new(&old).exists(), "the leftover stayed");
    // Its writer may be putting it in place right now.
    assert!(Path::new(&new).exists());
    assert!(theirs.exists());
}

/// A leftover this user can't remove (its directory read-only to it) stays,
/// and the lock is still taken: the sweep is only upkeep, and every ledger
/// write takes the lock.
#[test]
fn a_leftover_that_cant_be_removed_doesnt_keep_the_lock_from_being_taken() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    drop(Lock::take(dir.path()).unwrap());
    let stuck = replacement(&dir.path().join(ANCHOR_FILE), &[3; 8]);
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
    assert!(privileged || Path::new(&stuck).exists());
}
