//! A repository taken off conaryd's list retires: its pass drains its
//! local workers and live permissions before it lets go, over a GitHub that
//! answers HTTP, and again once GitHub recovers from failing it.
use super::Given;
use super::events_concurrent::kick;
use crate::events::Queue;
use crate::flow::{Data, Grant, Pause, Record, SETTLED, Scope};
use std::sync::Arc;

/// The machine paused, as an owner pauses it while it moves.
fn pause(root: &std::path::Path) {
    let paused = Pause {
        scope: Scope::Machine,
        reason: "the machine is moving".into(),
        at: 0,
    };
    crate::flow::pause::pause_machine(root, &paused).unwrap();
}

fn unlisted_runtime(root: &std::path::Path, api: &str) -> crate::events::Runtime {
    std::fs::write(root.join("flow.json"), "{}").unwrap();
    std::fs::write(root.join("policy.json"), "{}").unwrap();
    std::fs::write(root.join("secret"), b"s").unwrap();
    crate::events::Runtime {
        listen: "127.0.0.1:0".parse().unwrap(),
        secret_path: root.join("secret"),
        repos: vec!["o/keep".parse().unwrap()],
        data: root.to_path_buf(),
        flow_config: crate::events::FlowConfig::One(root.join("flow.json")),
        policy: root.join("policy.json"),
        token_command: "true".into(),
        anchor_repo: None,
        worker: "/nonexistent".into(),
        api: api.to_owned(),
    }
}

fn unfinished_work(path: std::path::PathBuf) -> crate::flow::jobs::Work {
    crate::flow::jobs::Work {
        purpose: crate::flow::jobs::Purpose::Proof,
        job: crate::flow::Job {
            id: "j1".into(),
            revision: crate::flow::Revision::default(),
            state: crate::flow::JobState::Running,
            started: 100,
            repeated: false,
        },
        path,
        deadline: 10_000,
        posted: false,
        recipes: Default::default(),
        tree: None,
        slotless: false,
        sized: None,
        wait_cap: None,
        handed: Vec::new(),
        sent: Default::default(),
    }
}

#[test]
fn an_unlisted_repo_drains_local_workers_and_live_permissions_before_retiring() {
    use super::github_http::{Answer, GitHub};
    use crate::events::Work;
    use serde_json::json;

    let (hub, url) = GitHub::serve(|method, _| match method {
        "GET" => Answer::ok(json!([])),
        _ => Answer::ok(json!({"id": 1})),
    });
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let queue = Arc::new(Queue::open(root).unwrap());
    let repo: conary_core::op::Repo = "o/r".parse().unwrap();
    let data = Data::open(root, &repo).unwrap();
    let worker_path = root.join("worker-1");
    let mut record = Record::default();
    record.live.insert(Grant::new("h", SETTLED));
    record.jobs.push(unfinished_work(worker_path.clone()));
    data.save(3, &record).unwrap();
    drop(data);

    pause(root);
    let now = 1000;
    kick(&queue, "o/r");
    let work = queue.take(now).unwrap().unwrap();
    assert_eq!(work, Work { repo: "o/r".into() });

    let runtime = unlisted_runtime(root, &url);
    let reports = runtime
        .retire(
            &Given,
            &conary_core::Kept::new(&root.join("ledger")),
            &work,
            &queue,
            None,
        )
        .unwrap();
    assert!(reports.is_empty(), "{reports:?}");
    assert_eq!(
        std::fs::read(worker_path.with_extension("cancel")).unwrap(),
        b"paused\n"
    );
    assert!(
        hub.asked()
            .iter()
            .any(|call| call.starts_with("POST ") && call.contains("/statuses/h")),
        "{:?}",
        hub.asked()
    );
    let saved = Data::read(root, &repo, 3).unwrap();
    assert!(saved.live.is_empty());
    assert!(saved.cleanup.is_empty());
    assert!(saved.memory.stopping.contains("j1"));
    assert!(!crate::flow::pause::vacating(root, &repo, now));
}

#[test]
fn an_unlisted_repo_retries_failed_retirement_cleanup_until_github_recovers() {
    use super::github_http::{Answer, GitHub};
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    let fail = Arc::new(AtomicBool::new(true));
    let fail_route = Arc::clone(&fail);
    let (hub, url) = GitHub::serve(move |method, _| {
        if fail_route.load(Ordering::Relaxed) {
            Answer::Reply {
                status: "500 Internal Server Error",
                headers: vec![],
                body: json!({"message": "down"}),
            }
        } else if method == "GET" {
            Answer::ok(json!([]))
        } else {
            Answer::ok(json!({"id": 1}))
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let queue = Arc::new(Queue::open(root).unwrap());
    let repo: conary_core::op::Repo = "o/r".parse().unwrap();
    let data = Data::open(root, &repo).unwrap();
    let worker_path = root.join("worker-2");
    let mut record = Record::default();
    record.live.insert(Grant::new("h", SETTLED));
    record.jobs.push(unfinished_work(worker_path.clone()));
    data.save(3, &record).unwrap();
    drop(data);

    let now = 1000;
    kick(&queue, "o/r");
    let work = queue.take(now).unwrap().unwrap();
    let runtime = unlisted_runtime(root, &url);
    let reports = runtime
        .retire(
            &Given,
            &conary_core::Kept::new(&root.join("ledger")),
            &work,
            &queue,
            None,
        )
        .unwrap();
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0].pr, 3);
    assert!(reports[0].error.is_some(), "{reports:?}");
    assert_eq!(
        std::fs::read(worker_path.with_extension("cancel")).unwrap(),
        b"obsolete\n"
    );
    let mid = Data::read(root, &repo, 3).unwrap();
    assert!(mid.live.is_empty());
    assert!(mid.has_cleanup_head("h"));

    queue.finish(&work, &reports, now).unwrap();
    assert_eq!(queue.take(now + 1).unwrap(), None);

    fail.store(false, Ordering::Relaxed);
    let retry = queue.take(now + 60).unwrap().unwrap();
    assert_eq!(retry.repo, "o/r");
    let reports2 = runtime
        .retire(
            &Given,
            &conary_core::Kept::new(&root.join("ledger")),
            &retry,
            &queue,
            None,
        )
        .unwrap();
    assert!(reports2.is_empty(), "{reports2:?}");
    assert!(
        hub.asked()
            .iter()
            .any(|call| call.starts_with("POST ") && call.contains("/statuses/h")),
        "{:?}",
        hub.asked()
    );
    let final_record = Data::read(root, &repo, 3).unwrap();
    assert!(final_record.cleanup.is_empty());
    assert!(!crate::flow::pause::vacating(root, &repo, now + 60));
}
