//! Temporaries a write-then-rename left in the flow's directories when it
//! was stopped before its rename are swept as the worker starts, and as a
//! pass opens a repository's directory: only the flow's own, and none a
//! live writer may be putting in place (FieldmouseWorks/Conary#693).
use crate::events::Queue;
use crate::flow::persist::Data;
use std::fs::{self, File, FileTimes};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Files directly in `dir`, by name, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn aged(path: &Path, by: Duration) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(SystemTime::now() - by))
        .unwrap();
}

/// The data directory a restart left a temporary in, a copy of the
/// legacy deliveries file `cn flow export-legacy` was putting in place:
/// once the worker's mailbox opens, under its lock, it's gone, whatever its
/// age, and every file that isn't one of the flow's temporaries is
/// untouched, but for the legacy file, imported into `flow.db` and kept
/// aside.
#[test]
fn a_leftover_temporary_in_the_data_directory_is_gone_once_the_worker_starts() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    fs::write(data.join("deliveries.json"), "{}").unwrap();
    fs::write(data.join(".tmpQ7xk2P"), "{\"a\":1}").unwrap();
    for theirs in [
        "notes.txt",
        ".tmp12345",
        ".tmpQ7xk2Pz",
        ".tmp-a_b1",
        "deliveries.json.bak",
    ] {
        fs::write(data.join(theirs), "x").unwrap();
    }
    let queue = Queue::open(data).unwrap();
    assert_eq!(
        names(data),
        [
            ".tmp-a_b1",
            ".tmp12345",
            ".tmpQ7xk2Pz",
            "deliveries.json.bak",
            "deliveries.json.migrated",
            "events.lock",
            "flow.db",
            "flow.db-shm",
            "flow.db-wal",
            "notes.txt",
        ]
    );
    drop(queue);
}

/// A repository's flow directory, which plugin workers and `cn flow pause`
/// write in without its lock: a pass opening it sweeps the flow's own
/// temporaries an hour old, and leaves a younger one, which a worker may be
/// putting in place right now.
#[test]
fn a_pass_sweeps_its_repositorys_old_leftovers_and_leaves_a_live_writers() {
    let dir = tempfile::tempdir().unwrap();
    let repo: conary_core::op::Repo = "o/r".parse().unwrap();
    let flow = crate::flow::persist::dir(dir.path(), &repo);
    fs::create_dir_all(&flow).unwrap();
    for name in [
        ".tmpOld111",
        ".tmpNew222",
        "pause",
        "durations.json",
        "notes",
    ] {
        fs::write(flow.join(name), "x").unwrap();
    }
    aged(
        &flow.join(".tmpOld111"),
        conary_core::leftover::STALE + Duration::from_secs(1),
    );
    let data = Data::open(dir.path(), &repo).unwrap();
    assert_eq!(
        names(&flow),
        [".tmpNew222", "durations.json", "lock", "notes", "pause"]
    );
    drop(data);
}

/// Every temporary the flow writes under is one the sweep knows, and no
/// file the flow keeps is.
#[test]
fn the_flows_temporaries_are_named_as_the_sweep_knows_them() {
    use crate::flow::persist::{is_temporary, temporary};
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..20 {
        let (_, path) = temporary(dir.path()).unwrap().keep().unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(is_temporary(name), "{name}");
    }
    for kept in [
        "events.json",
        "events.json.importing",
        "events.json.migrated",
        "events.lock",
        "deliveries.json",
        "flow.db",
        "flow.db-wal",
        "flow.db-shm",
        "mailbox.nudge",
        "3.json",
        "3-1.job",
        "3-1.answer",
        "3-1.cancel",
        "3-1.wait",
        "lock",
        "pause",
        "open",
        "durations.json",
        "retire.json",
    ] {
        assert!(!is_temporary(kept), "{kept}");
    }
}

/// A leftover this user can't remove from a repository's flow directory
/// (read-only to it) stays, and the directory still opens for the pass: the
/// sweep is only upkeep.
#[test]
fn a_leftover_that_cant_be_removed_doesnt_keep_a_pass_from_opening() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let repo: conary_core::op::Repo = "o/r".parse().unwrap();
    drop(Data::open(dir.path(), &repo).unwrap());
    let flow = crate::flow::persist::dir(dir.path(), &repo);
    fs::write(flow.join(".tmpStuck1"), "x").unwrap();
    aged(
        &flow.join(".tmpStuck1"),
        Duration::from_secs(60 * 60) + Duration::from_secs(1),
    );
    fs::set_permissions(&flow, fs::Permissions::from_mode(0o500)).unwrap();
    // One who can write here anyway, root, removes it; anyone else can't.
    let privileged = fs::write(flow.join("probe"), "").is_ok();
    let opened = Data::open(dir.path(), &repo);
    fs::set_permissions(&flow, fs::Permissions::from_mode(0o700)).unwrap();
    opened.unwrap();
    assert!(privileged || flow.join(".tmpStuck1").exists());
}
