//! Passes of different repositories run at once, one at a time per
//! repository: conaryd's worker and its mailbox. A pass held by a GitHub
//! that hangs is conary-github's to test, over HTTP.
use super::events_recovery::booked;
use crate::events::{Kick, Queue, Work};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

pub(super) fn kick(queue: &Queue, repo: &str) {
    queue
        .kick(Kick {
            repo: repo.into(),
            pr: None,
        })
        .unwrap();
}

#[test]
fn two_passes_of_one_repository_never_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Arc::new(Queue::open(dir.path()).unwrap());
    let running: Arc<Mutex<BTreeSet<String>>> = Arc::default();
    let overlapped = Arc::new(AtomicBool::new(false));
    let (started, passes) = mpsc::channel::<String>();
    let (go_on, release) = mpsc::channel::<()>();
    let release = Mutex::new(release);
    kick(&queue, "o/r");
    {
        let (queue, running, overlapped) = (
            Arc::clone(&queue),
            Arc::clone(&running),
            Arc::clone(&overlapped),
        );
        thread::spawn(move || {
            queue.work(
                |work: &Work| {
                    if !running.lock().unwrap().insert(work.repo.clone()) {
                        overlapped.store(true, Ordering::SeqCst);
                    }
                    started.send(work.repo.clone()).unwrap();
                    if work.repo == "o/r" {
                        release.lock().unwrap().recv().unwrap();
                    }
                    running.lock().unwrap().remove(&work.repo);
                    Ok(vec![])
                },
                |_, _| {},
            )
        });
    }
    let next = || passes.recv_timeout(Duration::from_secs(5)).ok();
    let none = || passes.recv_timeout(Duration::from_millis(300)).ok();
    assert_eq!(next().as_deref(), Some("o/r"));
    // Kicked again while its pass runs: its dirty bit, and another
    // repository's pass runs meanwhile.
    kick(&queue, "o/r");
    kick(&queue, "o/r");
    kick(&queue, "a/x");
    assert_eq!(next().as_deref(), Some("a/x"));
    assert_eq!(
        none(),
        None,
        "a second pass of o/r started beside its first"
    );
    go_on.send(()).unwrap();
    assert_eq!(
        next().as_deref(),
        Some("o/r"),
        "its kicks run it again after"
    );
    go_on.send(()).unwrap();
    assert_eq!(none(), None, "its kicks coalesce into one pass");
    assert!(!overlapped.load(Ordering::SeqCst));
}

#[test]
fn a_running_repositorys_status_echo_waits_for_its_pass_beside_anothers() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    kick(&queue, "o/r");
    let ours = queue.take(1).unwrap().unwrap();
    // Its status's event comes before the response naming its ID, while
    // another repository's pass is taken.
    queue.status("o/r", 7).unwrap();
    kick(&queue, "a/x");
    let theirs = queue.take(1).unwrap().unwrap();
    assert_eq!(theirs.repo, "a/x");
    queue.own_status("o/r", 7, 1).unwrap();
    queue.finish(&theirs, &[], 1).unwrap();
    queue.finish(&ours, &[], 1).unwrap();
    assert!(
        queue.take(2).unwrap().is_none(),
        "its own status's echo ran it again"
    );
}

#[test]
fn every_pass_running_as_conaryd_stopped_runs_again() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    kick(&queue, "a/x");
    kick(&queue, "o/r");
    queue.take(1).unwrap().unwrap();
    queue.take(1).unwrap().unwrap();
    drop(queue);
    let mut db = crate::events::store::FlowDb::open(dir.path()).unwrap();
    let running: Vec<String> = db.mailbox(None).unwrap().running.into_iter().collect();
    assert_eq!(running, ["a/x", "o/r"]);
    // An earlier conaryd, handed the mailbox, reads no repository running,
    // and kicks each it lists as it starts: the mailbox has no `active`
    // for it to misread.
    let why = crate::events::store::Why::new("test", "hand it back").unwrap();
    db.export_legacy(false, &why).unwrap();
    drop(db);
    let mailbox: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("events.json")).unwrap()).unwrap();
    assert_eq!(mailbox["running"], json!(["a/x", "o/r"]));
    assert_eq!(mailbox.get("active"), None);
    let queue = Queue::open(dir.path()).unwrap();
    let mut ran = vec![];
    while let Some(work) = queue.take(1).unwrap() {
        ran.push(work.repo);
    }
    assert_eq!(ran, ["a/x", "o/r"]);
}

#[test]
fn a_mailbox_an_earlier_conaryd_wrote_opens() {
    let dir = tempfile::tempdir().unwrap();
    let mailbox = json!({"pending": ["a/x"], "active": "o/r", "waits": {}});
    std::fs::write(dir.path().join("events.json"), mailbox.to_string()).unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    assert_eq!(queue.take(1).unwrap().unwrap().repo, "a/x");
}

/// Kicks, status events, bookings and a due recovery of a repository whose
/// pass runs wake nothing: its pass ending does.
#[test]
fn the_sleeper_waits_for_a_running_pass_rather_than_spin_on_its_repository() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Arc::new(Queue::open(dir.path()).unwrap());
    let now = crate::flow::jobs::now();
    kick(&queue, "o/r");
    let work = queue.take(now - 100).unwrap().unwrap();
    queue.finish(&work, &[booked(now + 1)], now - 100).unwrap();
    kick(&queue, "o/r");
    let work = queue.take(now - 100).unwrap().unwrap();
    assert_eq!(queue.fail(&work, now - 100, None).unwrap().at, now - 40);
    // Its recovery runs, its booking coming due and a kick and a status
    // event arriving meanwhile, for two seconds and more.
    let work = queue.take(now).unwrap().expect("its recovery is due");
    kick(&queue, "o/r");
    queue.status("o/r", 7).unwrap();
    let ending = {
        let queue = Arc::clone(&queue);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(2500));
            queue.finish(&work, &[], now).unwrap();
        })
    };
    let slept = Instant::now();
    let mut wakes = 0;
    while queue.take(crate::flow::jobs::now()).unwrap().is_none() {
        assert!(slept.elapsed() < Duration::from_secs(10), "never woken");
        queue.wait();
        wakes += 1;
    }
    assert!(
        slept.elapsed() >= Duration::from_secs(2),
        "{:?}",
        slept.elapsed()
    );
    assert!(
        wakes <= 3,
        "the sleeper woke {wakes} times for a running repository"
    );
    ending.join().unwrap();
}

/// A running pass's due recovery and booking are its own: neither runs it
/// again after it ends.
#[test]
fn a_running_pass_is_not_run_again_for_what_it_started_with() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    kick(&queue, "o/r");
    let work = queue.take(1).unwrap().unwrap();
    assert_eq!(queue.fail(&work, 1, None).unwrap().at, 61);
    let work = queue.take(61).unwrap().expect("its recovery");
    // Another repository's pass is taken while its recovery runs.
    kick(&queue, "a/x");
    let other = queue.take(62).unwrap().unwrap();
    assert_eq!(other.repo, "a/x");
    queue.finish(&other, &[], 62).unwrap();
    queue.finish(&work, &[booked(100)], 61).unwrap();
    assert!(queue.take(99).unwrap().is_none(), "its recovery ran twice");

    // A booking that comes due while its pass runs is that pass's to book
    // again or not.
    let work = queue.take(100).unwrap().expect("its booking");
    queue.finish(&work, &[booked(200)], 100).unwrap();
    kick(&queue, "o/r");
    let work = queue.take(150).unwrap().unwrap();
    kick(&queue, "a/x");
    let other = queue.take(201).unwrap().unwrap();
    assert_eq!(other.repo, "a/x");
    queue.finish(&other, &[], 201).unwrap();
    queue.finish(&work, &[], 150).unwrap();
    assert!(
        queue.take(202).unwrap().is_none(),
        "a booking its pass didn't renew ran it again"
    );
}
