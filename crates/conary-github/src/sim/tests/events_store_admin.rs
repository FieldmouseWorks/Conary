//! `flow.db` by hand (`cn flow db`): each repair is audited with its
//! reason and wakes a sleeping worker; the audit can't be rewritten; and a
//! database this build can't trust or read (a symlink, a newer schema, not
//! a flow database, a directory others may write in) is refused as it is.
use crate::events::store::{self, FlowDb, Why};
use crate::events::{Kick, Queue};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn why(reason: &str) -> Why {
    Why::new("operator (uid 1)", reason).unwrap()
}

fn kick(queue: &Queue, repo: &str) {
    queue
        .kick(Kick {
            repo: repo.into(),
            pr: None,
        })
        .unwrap();
}

/// A queue in `data` with `o/r` recovering after a failed pass that met
/// GitHub's rate limit, which holds everything for `limit` seconds.
fn troubled(data: &Path, now: u64, limit: u64) -> Queue {
    let queue = Queue::open(data).unwrap();
    kick(&queue, "o/r");
    let work = queue.take(now).unwrap().unwrap();
    queue.fail(&work, now, Some(limit)).unwrap();
    queue
}

#[test]
fn a_change_needs_a_one_line_reason() {
    for bad in ["", "  ", "two\nlines", &"x".repeat(1001)] {
        let err = Why::new("someone", bad).unwrap_err();
        assert!(err.refused(), "{bad:?}: {err}");
    }
    assert!(Why::new(" ", "fine").is_err(), "no actor");
}

#[test]
fn status_counts_every_table_and_sizes_its_files() {
    let dir = tempfile::tempdir().unwrap();
    let now = crate::flow::jobs::now();
    let queue = troubled(dir.path(), now, 600);
    queue.own_status("o/r", 9, now).unwrap();
    queue.status("o/s", 4).unwrap();
    let mut db = FlowDb::open(dir.path()).unwrap();
    let status = db.status().unwrap();
    assert_eq!(status.user_version, store::SCHEMA);
    assert_eq!(status.path, dir.path().join(store::DB));
    assert_eq!(status.counts.mailbox_repos, 1);
    assert_eq!(status.counts.recovery, 1);
    assert_eq!(status.counts.owned_statuses, 1);
    assert_eq!(status.counts.status_events, 1);
    assert_eq!(status.counts.pending + status.counts.running, 0);
    assert_eq!(status.limited, Some(now + 600));
    assert!(status.db_bytes > 0 && status.wal_bytes > 0, "{status:?}");
    assert!(status.legacy_waiting.is_empty());
    let shown = db.mailbox(Some("O/R")).unwrap();
    assert_eq!(shown.recovery.len(), 1);
    assert!(shown.status_events.is_empty(), "another repo's");
}

/// Clearing a recovery runs its retry now, and clearing the limit lets
/// every repository go: each audited, and each waking a worker asleep
/// until the old time.
#[cfg(target_os = "linux")]
#[test]
fn clearing_a_recovery_and_the_limit_wakes_a_sleeping_worker_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let now = crate::flow::jobs::now();
    // Asleep until the limit lets go, well past the test's patience.
    let queue = Arc::new(troubled(dir.path(), now, 30));
    let sleeper = {
        let queue = Arc::clone(&queue);
        std::thread::spawn(move || {
            let slept = Instant::now();
            queue.wait();
            slept.elapsed()
        })
    };
    std::thread::sleep(Duration::from_millis(200));
    let mut db = FlowDb::open(dir.path()).unwrap();
    let cleared = db
        .clear_recovery("o/r", &why("the token is fixed"))
        .unwrap();
    assert_eq!(cleared.attempts, 1);
    assert_eq!(
        db.clear_limit(&why("GitHub reset early")).unwrap(),
        now + 30
    );
    let slept = sleeper.join().unwrap();
    assert!(slept < Duration::from_secs(5), "slept {slept:?}");
    assert_eq!(queue.recovery("o/r").unwrap(), None);
    assert_eq!(queue.limited(now).unwrap(), None);
    assert_eq!(queue.take(now).unwrap().unwrap().repo, "o/r");
    // Nothing left to clear is refused, and audits nothing.
    assert!(db.clear_limit(&why("again")).unwrap_err().refused());
    assert!(
        db.clear_recovery("o/r", &why("again"))
            .unwrap_err()
            .refused()
    );
    let audit = db.audit(10).unwrap();
    let actions: Vec<_> = audit.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, ["clear-limit", "clear-recovery"], "newest first");
    assert_eq!(audit[0].why, "GitHub reset early");
    assert_eq!(audit[0].actor, "operator (uid 1)");
}

/// Taking a repository off running is for a stopped worker: refused while
/// one runs the mailbox, it puts the repository's pass back to pending.
#[test]
fn unstick_running_waits_for_the_worker_to_stop_and_keeps_the_pass() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    kick(&queue, "o/r");
    assert_eq!(queue.take(1).unwrap().unwrap().repo, "o/r");
    let mut db = FlowDb::open(dir.path()).unwrap();
    let err = db
        .unstick_running("o/r", &why("its pass hung"))
        .unwrap_err();
    assert!(
        err.refused() && err.to_string().contains("stop it first"),
        "{err}"
    );
    drop(queue);
    db.unstick_running("o/r", &why("its pass hung")).unwrap();
    let shown = db.mailbox(None).unwrap();
    assert!(shown.running.is_empty());
    assert_eq!(shown.pending.into_iter().collect::<Vec<_>>(), ["o/r"]);
    assert!(
        db.unstick_running("o/r", &why("again"))
            .unwrap_err()
            .refused()
    );
    assert_eq!(db.audit(10).unwrap()[0].action, "unstick-running");
}

#[test]
fn deliveries_are_pruned_or_cleared_and_checkpoint_truncates_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    let now = crate::flow::jobs::now();
    {
        let conn = rusqlite::Connection::open(dir.path().join(store::DB)).unwrap();
        store::deliveries::record(&conn, "old", now - 2 * store::deliveries::LIFETIME).unwrap();
        store::deliveries::record(&conn, "new", now).unwrap();
    }
    let mut db = FlowDb::open(dir.path()).unwrap();
    assert_eq!(db.prune_deliveries(&why("tidy")).unwrap(), 1);
    assert_eq!(db.status().unwrap().counts.deliveries, 1);
    assert_eq!(db.clear_deliveries(&why("start over")).unwrap(), 1);
    assert_eq!(db.status().unwrap().counts.deliveries, 0);
    drop(queue);
    let checkpoint = db.checkpoint(&why("before a backup")).unwrap();
    assert!(!checkpoint.busy, "{checkpoint:?}");
    assert_eq!(checkpoint.wal_bytes, 0);
    let actions: Vec<_> = db
        .audit(10)
        .unwrap()
        .into_iter()
        .map(|e| e.action)
        .collect();
    assert_eq!(
        actions,
        ["checkpoint", "clear-deliveries", "prune-deliveries"]
    );
}

/// While exported files wait to be imported, a change to what they hold
/// would be lost to the import that replaces it: refused, auditing
/// nothing, until a worker has imported them.
#[test]
fn a_change_waits_for_exported_files_to_be_imported() {
    let dir = tempfile::tempdir().unwrap();
    let now = crate::flow::jobs::now();
    drop(troubled(dir.path(), now, 600));
    let mut db = FlowDb::open(dir.path()).unwrap();
    db.export_legacy(false, &why("trying the conaryd before"))
        .unwrap();
    let refusals = [
        db.clear_recovery("o/r", &why("x")).unwrap_err(),
        db.clear_limit(&why("x")).unwrap_err(),
        db.unstick_running("o/r", &why("x")).unwrap_err(),
        db.prune_deliveries(&why("x")).unwrap_err(),
        db.clear_deliveries(&why("x")).unwrap_err(),
    ];
    for err in refusals {
        assert!(
            err.refused() && err.to_string().contains("waits to be imported"),
            "{err}"
        );
    }
    assert_eq!(db.audit(10).unwrap()[0].action, "export-legacy");
    drop(Queue::open(dir.path()).unwrap());
    assert_eq!(
        db.clear_recovery("o/r", &why("the token is fixed"))
            .unwrap()
            .attempts,
        1
    );
    assert_eq!(
        db.clear_limit(&why("GitHub reset early")).unwrap(),
        now + 600
    );
    db.prune_deliveries(&why("tidy")).unwrap();
}

#[test]
fn the_audit_is_append_only() {
    let dir = tempfile::tempdir().unwrap();
    drop(troubled(dir.path(), 10, 600));
    let mut db = FlowDb::open(dir.path()).unwrap();
    db.clear_limit(&why("test")).unwrap();
    let conn = rusqlite::Connection::open(dir.path().join(store::DB)).unwrap();
    for sql in ["UPDATE audit SET why = 'other'", "DELETE FROM audit"] {
        let err = conn.execute(sql, []).unwrap_err();
        assert!(err.to_string().contains("append-only"), "{sql}: {err}");
    }
    assert_eq!(db.audit(10).unwrap()[0].why, "test");
}

/// A database of a newer schema is refused, every byte of it left as it
/// was, and the legacy files beside it are left unimported.
#[test]
fn a_newer_schema_is_refused_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    drop(troubled(data, 10, 600));
    {
        let conn = rusqlite::Connection::open(data.join(store::DB)).unwrap();
        conn.pragma_update(None, "user_version", store::SCHEMA + 1)
            .unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    }
    let before = std::fs::read(data.join(store::DB)).unwrap();
    std::fs::write(data.join("events.json"), r#"{"pending":[],"waits":{}}"#).unwrap();
    let err = Queue::open(data).err().expect("opened a newer schema");
    assert!(
        err.to_string().contains("newer than this conary's"),
        "{err}"
    );
    assert!(listen(data).is_err(), "the listener opened a newer schema");
    let err = FlowDb::open(data).err().unwrap();
    assert!(err.refused(), "{err}");
    assert_eq!(std::fs::read(data.join(store::DB)).unwrap(), before);
    assert!(data.join("events.json").exists(), "imported anyway");
}

fn listen(data: &Path) -> crate::flow::persist::Result<crate::events::Receiver> {
    crate::events::Receiver::open(b"s".to_vec(), Box::new(|| Ok(vec![])), data)
}

#[test]
fn a_database_that_isnt_the_flows_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    {
        let conn = rusqlite::Connection::open(data.join(store::DB)).unwrap();
        conn.execute_batch("CREATE TABLE other (x)").unwrap();
    }
    let err = Queue::open(data).err().expect("opened another database");
    assert!(err.to_string().contains("isn't a flow database"), "{err}");
    // A missing table is damage, never made again empty.
    let dir = tempfile::tempdir().unwrap();
    drop(Queue::open(dir.path()).unwrap());
    {
        let conn = rusqlite::Connection::open(dir.path().join(store::DB)).unwrap();
        conn.execute_batch("DROP TABLE waits").unwrap();
    }
    let err = Queue::open(dir.path()).err().unwrap();
    assert!(err.to_string().contains("table waits is missing"), "{err}");
}

/// A symlink where the database, a sidecar of it or the worker's lock
/// would be is refused, never followed; so is a data directory others may
/// write in.
#[test]
fn symlinked_files_and_a_shared_directory_are_refused() {
    for name in [store::DB, "flow.db-wal", store::LOCK] {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let target = dir.path().join("elsewhere");
        std::os::unix::fs::symlink(&target, data.join(name)).unwrap();
        assert!(Queue::open(&data).is_err(), "{name}");
        assert!(!target.exists(), "{name}: followed the symlink");
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let err = Queue::open(dir.path()).err().unwrap();
    assert!(err.to_string().contains("written by others"), "{err}");
    assert!(!dir.path().join(store::DB).exists());
}

/// `cn flow db` opens only a database that's there: a mistyped directory
/// isn't made one.
#[test]
fn the_owner_never_makes_a_database() {
    let dir = tempfile::tempdir().unwrap();
    let err = FlowDb::open(dir.path()).err().unwrap();
    assert!(
        err.refused() && err.to_string().contains("check --data"),
        "{err}"
    );
    assert!(!dir.path().join(store::DB).exists());
    let err = FlowDb::open(&dir.path().join("nowhere")).err().unwrap();
    assert!(err.refused(), "{err}");
    assert!(!dir.path().join("nowhere").exists());
}

/// A database made by this build is private to its uid: mode 0600, its
/// directory 0700 when made for it.
#[test]
fn a_new_database_and_directory_are_private() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("made");
    let queue = Queue::open(&data).unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&data), 0o700);
    for name in [store::DB, "flow.db-wal", "flow.db-shm", store::LOCK] {
        assert_eq!(mode(&data.join(name)), 0o600, "{name}");
    }
    assert!(
        !data.join("CACHEDIR.TAG").exists(),
        "operational truth is never tagged as a cache"
    );
    // Its journal is durable: a crash loses no committed change.
    let conn = rusqlite::Connection::open(data.join(store::DB)).unwrap();
    let journal: String = conn
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .unwrap();
    assert_eq!(journal, "wal");
    // A worker stopped mid-pass leaves its repository running, committed:
    // the next one runs it again.
    kick(&queue, "o/r");
    assert_eq!(queue.take(1).unwrap().unwrap().repo, "o/r");
    drop(queue);
    let queue = Queue::open(&data).unwrap();
    assert_eq!(queue.take(1).unwrap().unwrap().repo, "o/r");
}
