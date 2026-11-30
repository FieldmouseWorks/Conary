//! The mailbox under the machine's pause: a repository with nothing to take
//! off starts no pass, so a drained machine asks GitHub nothing, and wakes
//! nothing either; its kicks, bookings and recovery wait, none dropped, for
//! the pause to lift. A pass that panics fails as any failed pass does.
use super::events_recovery::booked;
use crate::events::{Kick, Queue, Ran, Recovery};
use crate::flow::persist::Data;
use crate::flow::{Pause, Record, Scope};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn kick(queue: &Queue, repo: &str) {
    queue
        .kick(Kick {
            repo: repo.into(),
            pr: None,
        })
        .unwrap();
}
fn pause(root: &std::path::Path) {
    let paused = Pause {
        scope: Scope::Machine,
        reason: "the machine is moving".into(),
        at: 0,
    };
    crate::flow::pause::pause_machine(root, &paused).unwrap();
}
/// `repo`'s PR 3, granted permission to land: work to take off.
fn granted(root: &std::path::Path, repo: &str) {
    let data = Data::open(root, &repo.parse().unwrap()).unwrap();
    let mut record = Record::default();
    record.live.insert("h".into());
    data.save(3, &record).unwrap();
}

/// Paused, a repo with a kick pending, one with a booking due and one with
/// its recovery due start no pass, while one with a grant to take off
/// does; resumed, each of them does, none of what they had dropped.
#[test]
fn a_paused_machine_passes_only_the_repos_with_work_to_take_off() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let queue = Queue::open(root).unwrap();
    kick(&queue, "o/booked");
    let work = queue.take(10).unwrap().unwrap();
    queue.finish(&work, &[booked(20)], 10).unwrap();
    kick(&queue, "o/failed");
    let work = queue.take(10).unwrap().unwrap();
    queue.fail(&work, 10, None).unwrap();
    kick(&queue, "o/kicked");

    pause(root);
    granted(root, "o/granted");
    kick(&queue, "o/granted");
    let now = 1000;
    assert_eq!(queue.take(now).unwrap().unwrap().repo, "o/granted");
    assert_eq!(queue.take(now).unwrap(), None);

    crate::flow::pause::resume_machine(root).unwrap();
    let mut started: Vec<String> =
        std::iter::from_fn(|| queue.take(now).unwrap().map(|w| w.repo)).collect();
    started.sort();
    assert_eq!(started, ["o/booked", "o/failed", "o/kicked"]);
}

/// A machine's pause that doesn't read starts no pass, a repo with work
/// to take off included: no pass could tell what to stop.
#[test]
fn an_unreadable_machine_pause_starts_no_pass() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let queue = Queue::open(root).unwrap();
    granted(root, "o/granted");
    kick(&queue, "o/granted");
    std::fs::write(root.join("flow/machine.pause"), b"{").unwrap();
    assert_eq!(queue.take(10).unwrap(), None);
    std::fs::remove_file(root.join("flow/machine.pause")).unwrap();
    assert_eq!(queue.take(10).unwrap().unwrap().repo, "o/granted");
}

/// Paused, the sleeper doesn't spin on what the pause holds (a pending
/// kick, a due booking, a due recovery): it sleeps until a kick wakes it.
#[test]
fn a_paused_machines_sleeper_waits_for_a_kick_rather_than_spin() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let queue = Arc::new(Queue::open(&root).unwrap());
    let now = crate::flow::jobs::now();
    kick(&queue, "o/booked");
    let work = queue.take(now - 100).unwrap().unwrap();
    queue.finish(&work, &[booked(now - 50)], now - 100).unwrap();
    kick(&queue, "o/failed");
    let work = queue.take(now - 100).unwrap().unwrap();
    assert!(queue.fail(&work, now - 100, None).unwrap().at < now);
    kick(&queue, "o/kicked");
    pause(&root);

    let resuming = {
        let queue = Arc::clone(&queue);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(1500));
            crate::flow::pause::resume_machine(&root).unwrap();
            kick(&queue, "o/kicked");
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
        slept.elapsed() >= Duration::from_secs(1),
        "{:?}",
        slept.elapsed()
    );
    assert!(wakes <= 2, "the sleeper woke {wakes} times while paused");
    resuming.join().unwrap();
}

/// A pass that panics is a failed pass: its repo's recovery is booked and
/// it's no longer running, so it runs again at its retry, rather than being
/// held running with no pass for as long as conaryd lives.
#[test]
fn a_panicking_pass_books_its_repos_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    kick(&queue, "o/r");
    let ran = queue.run_one(|| 10, |_| panic!("a bug in a pass")).unwrap();
    assert_eq!(
        ran,
        Ran::Failed {
            repo: "o/r".into(),
            recovery: Recovery {
                at: 70,
                attempts: 1
            }
        }
    );
    assert_eq!(queue.take(69).unwrap(), None);
    assert_eq!(queue.take(70).unwrap().unwrap().repo, "o/r");
}

/// A panic past the pass, in what it's booked as or in the log, stops the
/// worker with an error, as a mailbox that can't be written does, rather
/// than ending its thread alone.
#[test]
fn a_panic_past_the_pass_stops_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    kick(&queue, "o/r");
    let stopped = queue.work(
        |_| Err("GitHub unavailable".into()),
        |_, _| panic!("the log can't be written"),
    );
    let Err(error) = stopped;
    assert!(error.is::<crate::events::Panicked>(), "{error}");
}

/// Ending a pass that isn't running is an error that changes nothing,
/// never a panic under the mailbox's lock that would poison it for every
/// webhook and pass after.
#[test]
fn ending_a_pass_that_isnt_running_is_an_error_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    kick(&queue, "o/r");
    let work = queue.take(10).unwrap().unwrap();
    queue.finish(&work, &[], 10).unwrap();
    let saved = std::fs::read(dir.path().join("events.json")).unwrap();
    assert!(queue.finish(&work, &[], 10).is_err());
    assert!(queue.fail(&work, 10, None).is_err());
    assert_eq!(queue.recovery("o/r"), None);
    assert_eq!(
        std::fs::read(dir.path().join("events.json")).unwrap(),
        saved
    );
    kick(&queue, "o/r");
    assert_eq!(queue.take(10).unwrap().unwrap().repo, "o/r");
}
