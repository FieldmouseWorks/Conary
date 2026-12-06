//! The worker's stop, as conaryd asks it on SIGTERM or SIGINT: no pass
//! starts after it, the passes running end, and the mailbox is closed with
//! its write-ahead log moved into `flow.db`.
use super::events::runtime;
use super::events_concurrent::kick;
use crate::events::{Queue, store};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

/// A stop that comes while a pass runs lets it end, booked, and starts no
/// other, kicked before or after: those stay pending for the next start.
#[test]
fn a_stop_lets_the_running_pass_end_and_starts_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Arc::new(Queue::open(dir.path()).unwrap());
    kick(&queue, "o/a");
    let (started, starts) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let released = std::sync::Mutex::new(released);
    let worker = {
        let queue = Arc::clone(&queue);
        thread::spawn(move || {
            queue.work(
                |work| {
                    started.send(work.repo.clone()).unwrap();
                    released.lock().unwrap().recv().unwrap();
                    Ok(vec![])
                },
                |_, _| {},
            )
        })
    };
    let next = || starts.recv_timeout(Duration::from_secs(5));
    assert_eq!(next().as_deref(), Ok("o/a"));
    queue.stop();
    kick(&queue, "o/b");
    kick(&queue, "o/a");
    // The pass running when the stop came ends after it: the worker waits.
    thread::sleep(Duration::from_millis(200));
    assert!(!worker.is_finished(), "the worker didn't wait for its pass");
    release.send(()).unwrap();
    worker.join().unwrap().unwrap();
    assert!(starts.try_recv().is_err(), "a pass started after the stop");
    let mailbox = queue.snapshot();
    assert!(mailbox.running.is_empty(), "{mailbox:?}");
    assert_eq!(
        mailbox
            .pending
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["o/a", "o/b"]
    );
    assert!(queue.take(u64::MAX).unwrap().is_none());
}

/// A worker asleep with nothing due wakes to a stop and returns.
#[test]
fn a_stop_wakes_a_sleeping_worker() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Arc::new(Queue::open(dir.path()).unwrap());
    let (done, stopped) = mpsc::channel();
    {
        let queue = Arc::clone(&queue);
        thread::spawn(move || {
            done.send(queue.work(|_| Ok(vec![]), |_, _| {}).is_ok())
                .unwrap()
        });
    }
    thread::sleep(Duration::from_millis(100));
    queue.stop();
    assert_eq!(stopped.recv_timeout(Duration::from_secs(5)), Ok(true));
}

/// Closed, the mailbox has its write-ahead log moved into `flow.db` and
/// takes no change after, so the log stays empty until conaryd exits.
#[test]
fn a_closed_mailbox_moves_its_log_and_takes_no_change() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    kick(&queue, "o/a");
    let wal = dir.path().join(format!("{}-wal", store::DB));
    let size = || std::fs::metadata(&wal).map_or(0, |m| m.len());
    assert!(size() > 0, "the kick wrote no log");
    queue.close().unwrap();
    assert_eq!(size(), 0);
    let refused = queue.kick(crate::events::Kick {
        repo: "o/b".into(),
        pr: None,
    });
    assert!(refused.is_err());
    assert!(queue.take(u64::MAX).is_err());
    assert_eq!(size(), 0);
    drop(queue);
    let reopened = Queue::open(dir.path()).unwrap();
    let pending = reopened.snapshot().pending;
    assert_eq!(pending.into_iter().collect::<Vec<_>>(), ["o/a"]);
}

/// A flow worker's exit is heard without holding the mailbox: the daemon
/// that launched it drops its queue as it stops, closing `flow.db`, however
/// long its workers run. One heard after kicks nothing, and needn't: the
/// next daemon kicks every repository as it starts.
#[test]
fn a_flow_workers_exit_doesnt_keep_the_mailbox() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime(dir.path(), "/nonexistent");
    let queue = Arc::new(Queue::open(&runtime.data).unwrap());
    let ended = runtime.launcher("o/a", &queue).ended.unwrap();
    assert_eq!(Arc::strong_count(&queue), 1);
    ended();
    let pending = queue.snapshot().pending;
    assert_eq!(pending.into_iter().collect::<Vec<_>>(), ["o/a"]);
    assert!(Arc::into_inner(queue).is_some());
    ended();
}
