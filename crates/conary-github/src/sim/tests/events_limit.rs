//! A pass that meets GitHub's rate limit stops there, and no pass of any
//! repository on that token asks GitHub again until the time it gave:
//! conaryd's mailbox driven through the real API over HTTP.
use super::events_concurrent::{api, kick, runtime};
use super::github_http::{ANCHOR, Answer, GitHub};
use crate::anchor;
use crate::events::{Queue, Ran};
use conary_core::log;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The repository whose pass meets the limit, first in the mailbox's order.
const LIMITED: &str = "o/a";
const OTHER: &str = "o/b";

#[test]
fn a_pass_that_meets_a_secondary_limit_holds_every_repository_on_its_token_until_retry_after() {
    holds_every_repository_for(
        vec![
            ("Retry-After", "60".into()),
            ("X-RateLimit-Remaining", "4000".into()),
        ],
        60,
    );
}

/// A secondary limit GitHub names only in its message, with no wait,
/// holds every repository for the minute its rate-limit guidance asks.
#[test]
fn a_secondary_limit_that_names_no_wait_holds_every_repository_a_minute() {
    holds_every_repository_for(vec![], 60);
}

/// The first list of LIMITED's PRs meets a secondary limit, answered with
/// `headers`, every list after it answering: the pass stops there, and no
/// repository's pass starts for `wait` seconds.
fn holds_every_repository_for(headers: Vec<(&'static str, String)>, wait: u64) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let limited = Arc::new(AtomicBool::new(false));
    let headers = Arc::new(headers);
    let (github, base) = {
        let limited = Arc::clone(&limited);
        GitHub::serve(move |method, path| {
            if method == "GET" && path.starts_with(&format!("/repos/{LIMITED}/pulls")) {
                if !limited.swap(true, Ordering::SeqCst) {
                    return Answer::Reply {
                        status: "403 Forbidden",
                        headers: headers.to_vec(),
                        body: json!({
                            "message": "You have exceeded a secondary rate limit. Please wait a few minutes before you try again."
                        }),
                    };
                }
                Answer::ok(json!([]))
            } else if method == "GET" && path.starts_with(&format!("/repos/{OTHER}/pulls")) {
                Answer::ok(json!([]))
            } else {
                Answer::GitHub
            }
        })
    };
    let ledger = root.join("ledger");
    anchor::init(&ledger, &log::key_path(&ledger), &api(&base), ANCHOR).unwrap();
    let ledger = conary_core::Kept::new(&ledger);
    let runtime = runtime(root, &base);
    let queue = Arc::new(Queue::open(&runtime.data).unwrap());
    kick(&queue, LIMITED);
    kick(&queue, OTHER);
    let pass = |work: &crate::events::Work| runtime.pass_through(api(&base), &ledger, work, &queue);
    let t0 = 1_000;

    // The limited repository's pass fails, and asks GitHub nothing after
    // the call the limit answered.
    let ran = queue.run_one(|| t0, pass).unwrap();
    let Ran::Failed { repo, recovery } = ran else {
        panic!("the limited pass didn't fail: {ran:?}");
    };
    assert_eq!(repo, LIMITED);
    assert_eq!(recovery.at, t0 + wait.max(60), "{recovery:?}");
    let asked = github.asked();
    let limit = asked
        .iter()
        .position(|a| a.starts_with(&format!("GET /repos/{LIMITED}/pulls")))
        .expect("the limited list was asked");
    assert_eq!(
        &asked[limit + 1..],
        &[] as &[String],
        "the pass asked GitHub again after it met the limit"
    );

    // For the time GitHub gave, no repository on that token starts a
    // pass, and GitHub is asked nothing.
    for t in t0 + 1..t0 + wait {
        assert_eq!(
            queue.run_one(|| t, pass).unwrap(),
            Ran::Idle,
            "a pass started {}s into the limit's {wait}",
            t - t0
        );
    }
    assert_eq!(github.asked(), asked, "GitHub was asked during the limit");

    // Then both repositories' passes run, and the limited one's list is
    // read again.
    let after = t0 + wait;
    assert_eq!(queue.run_one(|| after, pass).unwrap(), Ran::Finished);
    assert_eq!(queue.run_one(|| after, pass).unwrap(), Ran::Finished);
    assert_eq!(queue.run_one(|| after, pass).unwrap(), Ran::Idle);
    let resumed = github.asked();
    for repo in [LIMITED, OTHER] {
        assert!(
            resumed[asked.len()..]
                .iter()
                .any(|a| a.starts_with(&format!("GET /repos/{repo}/pulls"))),
            "{repo} wasn't read again: {resumed:?}"
        );
    }
    assert_eq!(queue.recovery(LIMITED).unwrap(), None);
}

/// The limit met opening the ledger, before the pass reads a PR, holds
/// every repository just the same.
#[test]
fn a_limit_met_opening_the_ledger_holds_every_repository() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let armed = Arc::new(AtomicBool::new(false));
    let (github, base) = {
        let armed = Arc::clone(&armed);
        GitHub::serve(move |method, path| {
            if method == "GET"
                && path.starts_with(&format!("/repos/{ANCHOR}/git/ref/"))
                && armed.swap(false, Ordering::SeqCst)
            {
                return Answer::Reply {
                    status: "429 Too Many Requests",
                    headers: vec![("Retry-After", "120".into())],
                    body: json!({"message": "You have exceeded a secondary rate limit."}),
                };
            }
            if method == "GET" && path.contains("/pulls") {
                return Answer::ok(json!([]));
            }
            Answer::GitHub
        })
    };
    let ledger = root.join("ledger");
    anchor::init(&ledger, &log::key_path(&ledger), &api(&base), ANCHOR).unwrap();
    let ledger = conary_core::Kept::new(&ledger);
    let runtime = runtime(root, &base);
    let queue = Arc::new(Queue::open(&runtime.data).unwrap());
    kick(&queue, LIMITED);
    kick(&queue, OTHER);
    armed.store(true, Ordering::SeqCst);
    let pass = |work: &crate::events::Work| runtime.pass_through(api(&base), &ledger, work, &queue);
    let t0 = 1_000;
    let asked = github.asked().len();
    let Ran::Failed { repo, recovery } = queue.run_one(|| t0, pass).unwrap() else {
        panic!("the pass didn't fail");
    };
    assert_eq!((repo.as_str(), recovery.at), (LIMITED, t0 + 120));
    assert_eq!(github.asked().len(), asked + 1, "{:?}", github.asked());
    assert_eq!(queue.limited(t0).unwrap(), Some(t0 + 120));
    assert_eq!(queue.run_one(|| t0 + 119, pass).unwrap(), Ran::Idle);
    assert_eq!(github.asked().len(), asked + 1);
    assert_eq!(queue.run_one(|| t0 + 120, pass).unwrap(), Ran::Finished);
    assert_eq!(queue.run_one(|| t0 + 120, pass).unwrap(), Ran::Finished);
}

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
