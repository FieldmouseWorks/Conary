//! The rate limit a pass met holds every repository on its token until the
//! time GitHub gave: conaryd's mailbox. A pass meeting one over HTTP is
//! conary-github's to test.
use super::events_concurrent::kick;
use crate::events::Queue;
use std::sync::Arc;

/// A limited pass's recovery is the later of its backoff and GitHub's wait;
/// the hold over every repository keeps the latest wait any pass met, even
/// across a restart; and a failure with no wait, no limit's, holds only its
/// own repository, by its backoff.
#[test]
fn the_hold_keeps_the_latest_wait_and_a_failure_with_none_holds_nothing_more() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    kick(&queue, "o/a");
    kick(&queue, "o/b");
    let a = queue.take(10).unwrap().unwrap();
    let b = queue.take(10).unwrap().unwrap();
    // Passes of both ran at once, and each met the limit.
    assert_eq!(queue.fail(&a, 10, Some(300),).unwrap().at, 310);
    assert_eq!(queue.limited(10).unwrap(), Some(310));
    // A shorter wait met after shortens nothing; its backoff is longer.
    assert_eq!(queue.fail(&b, 12, Some(30)).unwrap().at, 72);
    assert_eq!(queue.limited(12).unwrap(), Some(310));
    kick(&queue, "o/c");
    // o/b's recovery is due, and o/c is kicked: neither starts.
    assert_eq!(queue.take(309).unwrap(), None);
    drop(queue);
    let queue = Queue::open(dir.path()).unwrap();
    assert_eq!(queue.limited(309).unwrap(), Some(310));
    assert_eq!(queue.take(309).unwrap(), None);
    let mut ran = vec![];
    while let Some(work) = queue.take(310).unwrap() {
        ran.push(work.repo.clone());
        queue.finish(&work, &[], 310).unwrap();
    }
    assert_eq!(ran, ["o/a", "o/b", "o/c"]);
    assert_eq!(queue.limited(310).unwrap(), None);

    // No wait: its own backoff, and nothing else held.
    kick(&queue, "o/a");
    let a = queue.take(400).unwrap().unwrap();
    assert_eq!(queue.fail(&a, 400, None).unwrap().at, 460);
    assert_eq!(queue.limited(400).unwrap(), None);
    kick(&queue, "o/b");
    assert_eq!(queue.take(401).unwrap().unwrap().repo, "o/b");
}

/// While the limit holds every repository, a recovery or booking that falls
/// due wakes nothing before it lets go: the worker sleeps, rather than spin
/// on work it may not start.
#[test]
fn the_sleeper_sleeps_through_the_hold_however_much_falls_due() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Arc::new(Queue::open(dir.path()).unwrap());
    let now = crate::flow::jobs::now();
    // o/b's recovery is long overdue.
    kick(&queue, "o/b");
    let b = queue.take(now - 100).unwrap().unwrap();
    queue.fail(&b, now - 100, None).unwrap();
    // o/a's pass meets a limit, GitHub asking for two seconds.
    kick(&queue, "o/a");
    let a = queue.take(now).unwrap().unwrap();
    assert_eq!(a.repo, "o/a");
    queue.fail(&a, now, Some(2)).unwrap();
    let slept = std::time::Instant::now();
    let mut wakes = 0;
    let work = loop {
        if let Some(work) = queue.take(crate::flow::jobs::now()).unwrap() {
            break work;
        }
        assert!(slept.elapsed().as_secs() < 10, "never woken");
        queue.wait();
        wakes += 1;
    };
    assert_eq!(work.repo, "o/b");
    assert!(crate::flow::jobs::now() >= now + 2);
    assert!(wakes <= 3, "the sleeper spun: {wakes} wakes");
}
