//! The flow's `flow.db`: what a conaryd before it kept in `events.json`
//! and `deliveries.json` is imported once, however its openers race or
//! stop, never dropped; `cn flow export-legacy` writes every field of it
//! back; and deliveries go by an indexed, batched prune.
use super::events::signature;
use super::events_recovery::booked;
use crate::events::store::{self, FlowDb, LegacyDeliveries, LegacyMailbox, Why};
use crate::events::{Kick, Queue, Receiver, Recovery};
use crate::flow::{Pause, Scope};
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, Barrier};

/// A mailbox a conaryd before `flow.db` wrote, every field of it set: an
/// earlier conaryd's `active` among them, which nothing reads.
const EVENTS: &str = r#"{"pending":["a/pending"],"running":["a/running"],"active":"x/y",
"status_events":{"a/status":[11,12]},"owned_statuses":{"a/status":{"11":1000}},
"failures":{"a/done":{"7":2},"a/empty":{}},"waits":{"a/done":{"7":5000,"8":6000},"a/empty":{}},
"recovery":{"a/failed":{"at":4000,"attempts":3}},"limited":3000,
"machine_pause":{"scope":"machine","reason":"moving","at":900}}"#;

const DELIVERIES: &str = r#"{"d-old":100,"d-new":1000}"#;

fn legacy(data: &Path) {
    std::fs::write(data.join("events.json"), EVENTS).unwrap();
    std::fs::write(data.join("deliveries.json"), DELIVERIES).unwrap();
}

fn receiver(data: &Path) -> Receiver {
    Receiver::open(
        b"s".to_vec(),
        Box::new(|| Ok(vec!["o/r".into(), "o/s".into()])),
        data,
    )
    .unwrap()
}

fn why() -> Why {
    Why::new("test", "a test's change").unwrap()
}

/// The legacy files exported from `data`, read as a conaryd before
/// `flow.db` reads them.
fn exported(data: &Path) -> (LegacyMailbox, LegacyDeliveries) {
    let mut db = FlowDb::open(data).unwrap();
    db.export_legacy(false, &why()).unwrap();
    let read = |name: &str| std::fs::read(data.join(name)).unwrap();
    (
        serde_json::from_slice(&read("events.json")).unwrap(),
        serde_json::from_slice(&read("deliveries.json")).unwrap(),
    )
}

/// The audit's rows of `action`.
fn audited(data: &Path, action: &str) -> usize {
    FlowDb::open(data)
        .unwrap()
        .audit(1000)
        .unwrap()
        .iter()
        .filter(|e| e.action == action)
        .count()
}

fn names(data: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(data)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.contains(".json"))
        .collect();
    names.sort();
    names
}

/// The mailbox as `EVENTS` holds it, read by the legacy shape.
fn imported() -> LegacyMailbox {
    serde_json::from_str(EVENTS).unwrap()
}

#[test]
fn the_legacy_mailbox_and_deliveries_are_imported_once_and_kept_aside() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    legacy(data);
    let queue = Queue::open(data).unwrap();
    let receiver = receiver(data);
    assert_eq!(
        names(data),
        ["deliveries.json.migrated", "events.json.migrated"]
    );
    assert_eq!(
        std::fs::read_to_string(data.join("events.json.migrated")).unwrap(),
        EVENTS,
        "kept aside as it was"
    );
    let mut want = imported();
    // A conaryd starting runs again every pass that was running.
    want.pending.extend(std::mem::take(&mut want.running));
    assert_eq!(queue.snapshot(), want);
    drop((queue, receiver));
    assert_eq!(audited(data, "import-legacy"), 1);
    let (mailbox, deliveries) = exported(data);
    assert_eq!(mailbox, want);
    assert_eq!(
        deliveries,
        serde_json::from_str::<LegacyDeliveries>(DELIVERIES).unwrap()
    );
}

/// The listener and the worker open one data directory in either order,
/// or at once: the legacy files are imported once.
#[test]
fn concurrent_openers_import_once_in_either_order() {
    for order in ["receiver first", "queue first", "at once"] {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_path_buf();
        legacy(&data);
        match order {
            "receiver first" => {
                let r = receiver(&data);
                let q = Queue::open(&data).unwrap();
                drop((r, q));
            }
            "queue first" => {
                let q = Queue::open(&data).unwrap();
                let r = receiver(&data);
                drop((q, r));
            }
            _ => {
                let start = Arc::new(Barrier::new(9));
                let mut threads = Vec::new();
                // Receivers beside the one worker a data directory has at a
                // time.
                for _ in 0..8 {
                    let (data, start) = (data.clone(), Arc::clone(&start));
                    threads.push(std::thread::spawn(move || {
                        start.wait();
                        drop(receiver(&data));
                    }));
                }
                start.wait();
                drop(Queue::open(&data).unwrap());
                for t in threads {
                    t.join().unwrap();
                }
            }
        }
        assert_eq!(audited(&data, "import-legacy"), 1, "{order}");
        assert_eq!(
            names(&data),
            ["deliveries.json.migrated", "events.json.migrated"],
            "{order}"
        );
        assert_eq!(
            FlowDb::open(&data)
                .unwrap()
                .mailbox(None)
                .unwrap()
                .owned_statuses,
            imported().owned_statuses,
            "{order}"
        );
    }
}

/// An open stopped after its import committed, before it set the file
/// aside, leaves `.importing`: the next open knows it by its digest and
/// keeps what the mailbox came to since. One stopped before it committed
/// leaves one the next open imports.
#[test]
fn an_import_stopped_either_side_of_its_commit_is_finished_once() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    legacy(data);
    drop(Queue::open(data).unwrap());
    // Since: a kick, and the imported file back as an open that stopped
    // after its commit would have left it.
    let queue = Queue::open(data).unwrap();
    queue
        .kick(Kick {
            repo: "o/since".into(),
            pr: None,
        })
        .unwrap();
    drop(queue);
    std::fs::rename(
        data.join("events.json.migrated"),
        data.join("events.json.importing"),
    )
    .unwrap();
    let queue = Queue::open(data).unwrap();
    assert!(queue.snapshot().pending.contains("o/since"), "re-imported");
    assert_eq!(audited(data, "import-legacy"), 1);
    assert!(!data.join("events.json.importing").exists());
    drop(queue);

    // Stopped before its commit: renamed, never imported.
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    std::fs::write(data.join("events.json.importing"), EVENTS).unwrap();
    let queue = Queue::open(data).unwrap();
    assert!(queue.snapshot().pending.contains("a/pending"));
    assert_eq!(names(data), ["events.json.migrated"]);
}

/// A legacy file that doesn't read fails the open, loudly, and is left as
/// it was for whoever looks: nothing of it is dropped.
#[test]
fn a_legacy_file_that_doesnt_read_fails_the_open_and_stays() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    legacy(data);
    std::fs::write(data.join("deliveries.json"), "{not json").unwrap();
    let err = Queue::open(data).err().expect("opened over a torn file");
    assert!(err.to_string().contains("deliveries.json"), "{err}");
    assert_eq!(names(data), ["deliveries.json", "events.json"]);
    assert_eq!(
        std::fs::read_to_string(data.join("events.json")).unwrap(),
        EVENTS
    );
    assert!(Receiver::open(b"s".to_vec(), Box::new(|| Ok(vec![])), data).is_err());
    // Mended, it imports.
    std::fs::write(data.join("deliveries.json"), DELIVERIES).unwrap();
    drop(Queue::open(data).unwrap());
    assert_eq!(audited(data, "import-legacy"), 1);
}

/// A conaryd from before `flow.db`, run after it (a rollback), writes its
/// own files: the next open imports them, the newest, and keeps the earlier
/// ones aside too.
#[test]
fn files_a_rolled_back_conaryd_wrote_are_imported_and_nothing_is_written_over() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    legacy(data);
    drop(Queue::open(data).unwrap());
    let later = r#"{"pending":["o/later"],"waits":{}}"#;
    std::fs::write(data.join("events.json"), later).unwrap();
    let queue = Queue::open(data).unwrap();
    let mailbox = queue.snapshot();
    assert_eq!(mailbox.pending.into_iter().collect::<Vec<_>>(), ["o/later"]);
    assert_eq!(mailbox.limited, None);
    assert_eq!(
        names(data),
        [
            "deliveries.json.migrated",
            "events.json.migrated",
            "events.json.migrated.1"
        ]
    );
    assert_eq!(
        std::fs::read_to_string(data.join("events.json.migrated.1")).unwrap(),
        later
    );
}

/// Every field survives: the legacy files imported, the mailbox changed
/// by every kind of change there is, and exported, read back by the shape
/// a conaryd before `flow.db` reads, field for field.
#[test]
fn export_legacy_round_trips_every_field_after_every_kind_of_change() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    legacy(data);
    drop((Queue::open(data).unwrap(), receiver(data)));
    let (mailbox, deliveries) = exported(data);
    let mut want = imported();
    want.pending.extend(std::mem::take(&mut want.running));
    assert_eq!(mailbox, want);
    assert_eq!(deliveries.len(), 2);

    // The exported files are imported again by the next open, as a
    // conaryd with `flow.db` starting after a rollback does.
    let now = 10_000;
    let queue = Queue::open(data).unwrap();
    let mut receiver = receiver(data);
    let pull = serde_json::to_vec(&json!({
        "repository": {"full_name": "o/r"}, "pull_request": {"number": 3}
    }))
    .unwrap();
    let sig = signature(b"s", &pull);
    let mut receive = |id: &str, event: &str, body: &[u8], sig: &str| {
        receiver.receive(Some(sig), id, event, body, now, &queue)
    };
    assert_eq!(receive("d-new", "pull_request", &pull, &sig), 202);
    assert_eq!(receive("d-3", "pull_request", &pull, &sig), 202);
    let status =
        serde_json::to_vec(&json!({"repository": {"full_name": "o/s"}, "id": 21})).unwrap();
    let status_sig = signature(b"s", &status);
    assert_eq!(receive("d-4", "status", &status, &status_sig), 202);
    queue.own_status("o/s", 21, now).unwrap();
    queue
        .kick(Kick {
            repo: "a/kicked".into(),
            pr: None,
        })
        .unwrap();
    // No machine pause written: the one the mailbox acted on is dropped.
    let done = queue.take(now).unwrap().unwrap();
    assert_eq!(done.repo, "a/done");
    let mut failing = booked(0);
    failing.pr = 7;
    failing.next = None;
    failing.error = Some("its check failed".into());
    let mut waiting = booked(now + 500);
    waiting.pr = 9;
    queue.finish(&done, &[failing, waiting], now).unwrap();
    let failed = queue.take(now).unwrap().unwrap();
    assert_eq!(failed.repo, "a/failed");
    assert_eq!(
        queue.fail(&failed, now, Some(120)).unwrap(),
        Recovery {
            at: now + 480,
            attempts: 4
        }
    );
    let paused = Pause {
        scope: Scope::Machine,
        reason: "moving again".into(),
        at: now,
    };
    crate::flow::pause::pause_machine(data, &paused).unwrap();
    assert_eq!(queue.take(now + 1).unwrap(), None, "the limit holds them");
    drop((queue, receiver));

    let (mailbox, deliveries) = exported(data);
    let want = LegacyMailbox {
        pending: ["a/kicked", "a/pending", "a/running", "a/status", "o/r"]
            .map(String::from)
            .into(),
        running: Default::default(),
        status_events: Default::default(),
        owned_statuses: [
            ("a/status".into(), [(11, 1000)].into()),
            ("o/s".into(), [(21, now)].into()),
        ]
        .into(),
        failures: [
            ("a/done".into(), [(7, 3)].into()),
            ("a/empty".into(), Default::default()),
        ]
        .into(),
        waits: [
            ("a/done".into(), [(7, now + 240), (9, now + 500)].into()),
            ("a/empty".into(), Default::default()),
        ]
        .into(),
        recovery: [(
            "a/failed".into(),
            Recovery {
                at: now + 480,
                attempts: 4,
            },
        )]
        .into(),
        limited: Some(now + 120),
        machine_pause: Some(paused),
    };
    assert_eq!(mailbox, want);
    let want: LegacyDeliveries = [
        ("d-old".into(), 100),
        ("d-new".into(), 1000),
        ("d-3".into(), now),
        ("d-4".into(), now),
    ]
    .into();
    assert_eq!(deliveries, want);
}

/// Exporting while a worker runs the mailbox, or over legacy files there,
/// is refused, and writes nothing.
#[test]
fn export_legacy_is_refused_beside_a_worker_or_over_files_unless_forced() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let queue = Queue::open(data).unwrap();
    let mut db = FlowDb::open(data).unwrap();
    let err = db.export_legacy(false, &why()).unwrap_err();
    assert!(
        err.refused() && err.to_string().contains("stop it first"),
        "{err}"
    );
    assert!(!data.join("events.json").exists());
    drop(queue);
    db.export_legacy(false, &why()).unwrap();
    let err = db.export_legacy(false, &why()).unwrap_err();
    assert!(
        err.refused() && err.to_string().contains("--force"),
        "{err}"
    );
    db.export_legacy(true, &why()).unwrap();
    assert_eq!(audited(data, "export-legacy"), 2);
}

/// A redelivery within the day is taken once; one after it, again. An
/// expired delivery is no longer seen before the batch that drops it.
#[test]
fn a_delivery_is_taken_once_a_day_and_expired_ones_go_in_batches() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let queue = Queue::open(data).unwrap();
    let mut receiver = receiver(data);
    let body = serde_json::to_vec(&json!({
        "repository": {"full_name": "o/r"}, "pull_request": {"number": 3}
    }))
    .unwrap();
    let sig = signature(b"s", &body);
    let day = store::deliveries::LIFETIME;
    let mut receive =
        |id: &str, at: u64| receiver.receive(Some(&sig), id, "pull_request", &body, at, &queue);
    assert_eq!(receive("once", 1), 202);
    assert!(queue.take(1).unwrap().is_some());
    assert_eq!(receive("once", day), 202);
    assert!(queue.take(day).unwrap().is_none(), "taken twice in a day");
    // A day on, it's taken again, over its expired record.
    let work = Queue::snapshot(&queue).running.into_iter().next().unwrap();
    queue
        .finish(&crate::events::Work { repo: work }, &[], day)
        .unwrap();
    assert_eq!(receive("once", day + 1), 202);
    assert!(queue.take(day + 1).unwrap().is_some());
    // A batch of deliveries that expire, kept until a batch after them
    // drops them all at once.
    let every = store::deliveries::PRUNE_EVERY;
    for i in 0..every {
        assert_eq!(receive(&format!("d{i}"), day + 2), 202);
    }
    let count = || FlowDb::open(data).unwrap().status().unwrap().counts;
    assert_eq!(count().deliveries, u64::from(every) + 1);
    let later = 3 * day + 3;
    for i in 0..every {
        assert_eq!(receive(&format!("late{i}"), later), 202);
    }
    assert_eq!(
        count().deliveries,
        u64::from(every),
        "the batch dropped the expired ones, and only those"
    );
}

/// The prune is an indexed delete, never a scan or a rewrite of the rest.
#[test]
fn expired_deliveries_and_owned_statuses_go_by_their_index() {
    let dir = tempfile::tempdir().unwrap();
    drop(Queue::open(dir.path()).unwrap());
    let conn = rusqlite::Connection::open(dir.path().join(store::DB)).unwrap();
    let plan = |sql: &str| -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, String>(3)).unwrap();
        rows.map(Result::unwrap).collect::<Vec<_>>().join("; ")
    };
    let deliveries = plan("DELETE FROM deliveries WHERE expires_at <= 5");
    assert!(
        deliveries.contains("INDEX deliveries_expires_at"),
        "{deliveries}"
    );
    let owned = plan("DELETE FROM owned_statuses WHERE repo = 'o/r' AND expires_at <= 5");
    assert!(owned.contains("INDEX owned_statuses_expires_at"), "{owned}");
}
