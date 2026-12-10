//! A pass that meets GitHub's rate limit stops there, and no pass of any
//! repository on that token asks GitHub again until the time it gave:
//! conaryd's mailbox driven through the real API over HTTP.
use super::events_concurrent::{kick, runtime};
use super::github_http::{ANCHOR, Answer, GitHub};
use super::{Given, api};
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
    let pass = |work: &crate::events::Work| runtime.pass(&Given, &ledger, work, &queue, None);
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

/// The limit met opening the ledger (when a pass opens it on demand to
/// flush unpublished ops) holds every repository just the same.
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
    // An unpublished op so `pass` opens the anchored ledger on demand to flush it.
    {
        let key = log::load_signing_key(&log::key_path(&ledger)).unwrap();
        let anchor = log::load_anchor(&ledger).unwrap();
        let mut store =
            conary_core::Store::open(log::Lock::take(&ledger).unwrap(), key, anchor).unwrap();
        store
            .record(conary_core::op::Body::Observe {
                change: conary_core::id::ChangeId::new().unwrap(),
                repo: "x/y".parse().unwrap(),
                pr: 1,
                author: conary_core::op::Actor {
                    kind: conary_core::op::ActorKind::Person,
                    login: "someone".into(),
                    id: None,
                    session: None,
                },
            })
            .unwrap();
    }
    let ledger = conary_core::Kept::new(&ledger);
    let runtime = runtime(root, &base);
    let queue = Arc::new(Queue::open(&runtime.data).unwrap());
    kick(&queue, LIMITED);
    kick(&queue, OTHER);
    armed.store(true, Ordering::SeqCst);
    let pass = |work: &crate::events::Work| runtime.pass(&Given, &ledger, work, &queue, None);
    let t0 = 1_000;
    let asked = github.asked().len();
    let Ran::Failed { repo, recovery } = queue.run_one(|| t0, pass).unwrap() else {
        panic!("the pass didn't fail");
    };
    assert_eq!((repo.as_str(), recovery.at), (LIMITED, t0 + 120));
    assert_eq!(github.asked().len(), asked + 2, "{:?}", github.asked());
    assert_eq!(queue.limited(t0).unwrap(), Some(t0 + 120));
    assert_eq!(queue.run_one(|| t0 + 119, pass).unwrap(), Ran::Idle);
    assert_eq!(github.asked().len(), asked + 2);
    assert_eq!(queue.run_one(|| t0 + 120, pass).unwrap(), Ran::Finished);
    assert_eq!(queue.run_one(|| t0 + 120, pass).unwrap(), Ran::Finished);
}
