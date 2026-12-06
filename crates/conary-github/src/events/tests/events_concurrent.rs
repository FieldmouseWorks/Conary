//! Passes of different repositories run at once, one at a time per
//! repository: conaryd's worker over a GitHub that answers HTTP, both
//! repositories' passes writing to one ledger anchored in a third.
use super::github_http::{ANCHOR, Answer, GitHub};
use super::{CALL_FOR, Given, api};
use crate::anchor;
use crate::events::{FlowConfig, Kick, Queue, Recovery, Runtime};
use conary_core::log;
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// The repository whose API hangs, first in the mailbox's order.
const HANGING: &str = "o/a";
const ANSWERING: &str = "o/b";

/// GitHub, over HTTP: every call about [`HANGING`] held unanswered, and
/// [`ANSWERING`] an empty repository.
fn serve() -> (Arc<GitHub>, String) {
    GitHub::serve(|method, path| {
        if path.starts_with(&format!("/repos/{HANGING}/")) {
            Answer::Hang
        } else if method == "GET" && path.starts_with(&format!("/repos/{ANSWERING}/pulls")) {
            Answer::ok(json!([]))
        } else {
            Answer::GitHub
        }
    })
}

/// conaryd's configuration for both repositories, the ledger anchored in
/// [`ANCHOR`]: each repository's pass opens the ledger for writing.
pub(super) fn runtime(root: &Path, base: &str) -> Runtime {
    std::fs::write(root.join("flow.json"), "{}").unwrap();
    std::fs::write(root.join("policy.json"), "{}").unwrap();
    Runtime {
        listen: "127.0.0.1:0".parse().unwrap(),
        secret_path: root.join("secret"),
        repos: vec![HANGING.parse().unwrap(), ANSWERING.parse().unwrap()],
        data: root.join("data"),
        flow_config: FlowConfig::One(root.join("flow.json")),
        policy: root.join("policy.json"),
        token_command: "unused".into(),
        anchor_repo: Some(ANCHOR.into()),
        worker: root.join("cn"),
        api: base.into(),
    }
}

pub(super) fn kick(queue: &Queue, repo: &str) {
    queue
        .kick(Kick {
            repo: repo.into(),
            pr: None,
        })
        .unwrap();
}

#[derive(Debug, PartialEq, Eq)]
enum Heard {
    Passed(String),
    Failed(String, Recovery),
}

#[test]
fn a_repository_whose_api_hangs_delays_only_its_own_pass() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (github, base) = serve();
    let ledger = root.join("ledger");
    anchor::init(&ledger, &log::key_path(&ledger), &api(&base), ANCHOR).unwrap();
    let ledger = conary_core::Kept::new(&ledger);
    let runtime = runtime(root, &base);
    let queue = Arc::new(Queue::open(&runtime.data).unwrap());
    kick(&queue, HANGING);
    let started = Instant::now();
    let (tx, heard) = mpsc::channel();
    {
        let queue = Arc::clone(&queue);
        thread::spawn(move || {
            let failed = tx.clone();
            queue.work(
                |work| {
                    let reports = runtime.pass(&Given, &ledger, work, &queue, None);
                    if reports.is_ok() {
                        tx.send(Heard::Passed(work.repo.clone())).unwrap();
                    }
                    reports
                },
                |repo, recovery| failed.send(Heard::Failed(repo.into(), recovery)).unwrap(),
            )
        });
    }
    let next = || heard.recv_timeout(CALL_FOR * 4).unwrap();
    // The second repository is kicked once the first's read hangs.
    while github.hanging() == 0 {
        assert!(started.elapsed() < CALL_FOR, "the first's read never came");
        thread::sleep(Duration::from_millis(10));
    }
    kick(&queue, ANSWERING);

    // Its pass ends while the first's read still hangs.
    let first = next();
    assert_eq!(
        first,
        Heard::Passed(ANSWERING.into()),
        "the second repository's pass waited behind the first's hanging read"
    );
    assert_eq!(github.hanging(), 1, "the first's read is still held");
    let asked = github.asked();
    assert!(
        asked
            .iter()
            .any(|a| a.starts_with(&format!("GET /repos/{ANSWERING}/"))),
        "{asked:?}"
    );

    // Once its read's deadline passes, the first books its recovery.
    let Heard::Failed(repo, recovery) = next() else {
        panic!("the hanging repository's pass didn't fail");
    };
    assert_eq!(repo, HANGING);
    assert_eq!(recovery.attempts, 1);
    assert!(started.elapsed() >= CALL_FOR, "{:?}", started.elapsed());
    assert_eq!(github.hanging(), 0);
    assert_eq!(queue.recovery(HANGING).unwrap(), Some(recovery));
    assert_eq!(queue.recovery(ANSWERING).unwrap(), None);
}
