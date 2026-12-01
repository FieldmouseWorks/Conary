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

/// Writing the machine pause wakes a sleeper waiting on a future booking so a
/// vacating repository drains promptly; once nothing vacates (or another future
/// wait is booked), the paused sleeper does not spin.
#[cfg(target_os = "linux")]
#[test]
fn a_machine_pause_wakes_a_sleeping_worker_to_vacate_without_spinning() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let queue = Arc::new(Queue::open(&root).unwrap());
    let now = crate::flow::jobs::now();
    kick(&queue, "o/worker");
    let work = queue.take(now).unwrap().unwrap();
    queue.finish(&work, &[booked(now + 3600)], now).unwrap();
    granted(&root, "o/worker");

    let wakes = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let waiter = {
        let queue = Arc::clone(&queue);
        let wakes = Arc::clone(&wakes);
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let now = crate::flow::jobs::now();
                if let Some(work) = queue.take(now).unwrap() {
                    let _ = tx.send(work);
                    return;
                }
                queue.wait();
                wakes.fetch_add(1, Ordering::Relaxed);
            }
        })
    };

    thread::sleep(Duration::from_millis(200));
    assert_eq!(wakes.load(Ordering::Relaxed), 0);
    let paused_at = Instant::now();
    pause(&root);
    let woken = match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(work) => {
            waiter.join().unwrap();
            work
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            kick(&queue, "o/worker");
            waiter.join().unwrap();
            panic!("machine pause did not wake sleeping worker");
        }
    };
    assert_eq!(woken.repo, "o/worker");
    assert!(
        paused_at.elapsed() < Duration::from_secs(3),
        "wake took {:?}",
        paused_at.elapsed()
    );

    // Finishing while still vacating (booked for later) does not spin.
    let now = crate::flow::jobs::now();
    queue.finish(&woken, &[booked(now + 3600)], now).unwrap();
    assert_eq!(queue.take(crate::flow::jobs::now()).unwrap(), None);

    let vacating_wakes = Arc::new(AtomicUsize::new(0));
    let vacating_stop = Arc::new(AtomicBool::new(false));
    let vacating_sleeper = {
        let queue = Arc::clone(&queue);
        let vacating_wakes = Arc::clone(&vacating_wakes);
        let vacating_stop = Arc::clone(&vacating_stop);
        thread::spawn(move || {
            while !vacating_stop.load(Ordering::Relaxed)
                && queue.take(crate::flow::jobs::now()).unwrap().is_none()
            {
                queue.wait();
                vacating_wakes.fetch_add(1, Ordering::Relaxed);
            }
        })
    };
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        vacating_wakes.load(Ordering::Relaxed),
        0,
        "paused vacating queue spun while booked for later"
    );
    vacating_stop.store(true, Ordering::Relaxed);
    kick(&queue, "o/unblock");
    vacating_sleeper.join().unwrap();
    let unblock = queue.take(crate::flow::jobs::now()).unwrap();
    assert_eq!(unblock, None);

    // Once nothing vacates, the paused queue stays asleep until resumed.
    Data::open(&root, &"o/worker".parse().unwrap())
        .unwrap()
        .save(3, &Record::default())
        .unwrap();
    kick(&queue, "o/worker");

    let idle_wakes = Arc::new(AtomicUsize::new(0));
    let idle_stop = Arc::new(AtomicBool::new(false));
    let (idle_tx, idle_rx) = mpsc::channel();
    let idle = {
        let queue = Arc::clone(&queue);
        let idle_wakes = Arc::clone(&idle_wakes);
        let idle_stop = Arc::clone(&idle_stop);
        thread::spawn(move || {
            while !idle_stop.load(Ordering::Relaxed) {
                if let Some(work) = queue.take(crate::flow::jobs::now()).unwrap() {
                    let _ = idle_tx.send(work);
                    return;
                }
                queue.wait();
                idle_wakes.fetch_add(1, Ordering::Relaxed);
            }
        })
    };
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        idle_wakes.load(Ordering::Relaxed),
        0,
        "paused drained queue spun"
    );

    crate::flow::pause::resume_machine(&root).unwrap();
    let resumed = match idle_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(work) => {
            idle.join().unwrap();
            work
        }
        Err(_) => {
            idle_stop.store(true, Ordering::Relaxed);
            kick(&queue, "o/worker");
            idle.join().unwrap();
            panic!("resume_machine did not wake sleeping queue");
        }
    };
    assert!(
        resumed.repo == "o/worker" || resumed.repo == "o/unblock",
        "{resumed:?}"
    );
}

/// A newly written machine pause lets a vacating repo take its first pass
/// at once instead of waiting out a pre-pause recovery backoff; a new failure
/// during the pause still backs off.
#[test]
fn a_new_machine_pause_bypasses_an_existing_recovery_delay_to_vacate() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let queue = Queue::open(root).unwrap();
    let now = 1000;
    kick(&queue, "o/r");
    let work = queue.take(now).unwrap().unwrap();
    let prior = queue.fail(&work, now, None).unwrap();
    assert_eq!(
        prior,
        Recovery {
            at: 1060,
            attempts: 1
        }
    );
    assert_eq!(queue.take(now + 10).unwrap(), None);

    granted(root, "o/r");
    pause(root);
    let vacate = queue.take(now + 10).unwrap().unwrap();
    assert_eq!(vacate.repo, "o/r");

    let next = queue.fail(&vacate, now + 10, None).unwrap();
    assert_eq!(
        next,
        Recovery {
            at: now + 10 + 120,
            attempts: 2
        }
    );
    assert_eq!(queue.take(now + 10).unwrap(), None);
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
    use crate::{Api, Tokens};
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
    record.live.insert("h".into());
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
        .retire_through(
            Api::new(&url, Tokens::given("t")),
            &conary_core::Kept::new(&root.join("ledger")),
            &work,
            &queue,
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
    use crate::{Api, Tokens};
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
    record.live.insert("h".into());
    record.jobs.push(unfinished_work(worker_path.clone()));
    data.save(3, &record).unwrap();
    drop(data);

    let now = 1000;
    kick(&queue, "o/r");
    let work = queue.take(now).unwrap().unwrap();
    let runtime = unlisted_runtime(root, &url);
    let reports = runtime
        .retire_through(
            Api::new(&url, Tokens::given("t")),
            &conary_core::Kept::new(&root.join("ledger")),
            &work,
            &queue,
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
    assert!(mid.cleanup.contains("h"));

    queue.finish(&work, &reports, now).unwrap();
    assert_eq!(queue.take(now + 1).unwrap(), None);

    fail.store(false, Ordering::Relaxed);
    let retry = queue.take(now + 60).unwrap().unwrap();
    assert_eq!(retry.repo, "o/r");
    let reports2 = runtime
        .retire_through(
            Api::new(&url, Tokens::given("t")),
            &conary_core::Kept::new(&root.join("ledger")),
            &retry,
            &queue,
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

const EACH_ANCHOR: &str = "conary-test/ledger";

struct PendingLandingFixture {
    case: super::flow_pass_case::Case,
    ledger: std::path::PathBuf,
    verifying: ed25519_dalek::VerifyingKey,
    merged_sha: String,
    policy_path: std::path::PathBuf,
    secret_path: std::path::PathBuf,
    keep_flow: std::path::PathBuf,
    retired_flow: std::path::PathBuf,
}

fn each_retire_fixture() -> PendingLandingFixture {
    use super::flow_pass_case::{Case, REPO};
    use crate::anchor;
    use crate::sim::Call;
    use conary_core::log;
    use serde_json::json;

    let case = Case::new();
    case.clean_review();
    let root = case.dir.path();
    let ledger = root.join("ledger");
    let key_path = log::key_path(&ledger);
    anchor::init(&ledger, &key_path, &case.hub, EACH_ANCHOR).unwrap();
    let signing = log::load_signing_key(&key_path).unwrap();
    let verifying = signing.verifying_key();
    let mut anchored = anchor::open(&ledger, signing, &case.hub, EACH_ANCHOR).unwrap();

    case.hub.fail(Call::Land);
    let repo: conary_core::op::Repo = REPO.parse().unwrap();
    let pass = crate::flow::Pass {
        config: &case.config,
        policy: &case.policy,
        root,
        launcher: &case.deferred,
        now: crate::flow::jobs::now(),
        dry_run: false,
        ledger: None,
    };
    let reports = pass
        .run(&case.hub, &repo, None, Some(&mut anchored.store))
        .unwrap();
    assert!(
        reports.iter().any(|r| r.pr == 3 && r.error.is_some()),
        "{reports:?}"
    );
    anchored.publish(&case.hub).unwrap();
    drop(anchored);

    case.hub.heal(Call::Land);
    let message = crate::train::Message::new("landed", 3, []);
    let merged_sha = case.hub.squash(REPO, 3, &super::head(3), &message).unwrap();

    let policy_path = root.join("policy.json");
    let secret_path = root.join("secret");
    let keep_flow = root.join("keep-flow.json");
    let retired_flow = root.join("retired-flow.json");
    std::fs::write(&policy_path, "{}").unwrap();
    std::fs::write(&secret_path, b"s").unwrap();
    std::fs::write(&keep_flow, "{}").unwrap();
    std::fs::write(
        &retired_flow,
        json!({"settings": {"flow_authors": [crate::sim::account(crate::sim::STEWARD)]}})
            .to_string(),
    )
    .unwrap();

    PendingLandingFixture {
        case,
        ledger,
        verifying,
        merged_sha,
        policy_path,
        secret_path,
        keep_flow,
        retired_flow,
    }
}

fn assert_retired_landed(fixture: &PendingLandingFixture) {
    use super::flow_pass_case::REPO;
    use conary_core::log;
    use conary_core::op::Body;

    let root = fixture.case.dir.path();
    let repo: conary_core::op::Repo = REPO.parse().unwrap();
    let saved = Data::read(root, &repo, 3).unwrap();
    assert!(saved.landing.is_none(), "{:?}", saved.landing);
    assert!(saved.pending.is_empty(), "{:?}", saved.pending);
    assert!(saved.live.is_empty());
    assert!(saved.cleanup.is_empty());
    assert!(!crate::flow::pause::vacating(
        root,
        &repo,
        crate::flow::jobs::now()
    ));

    let ops = log::read(&fixture.ledger, &fixture.verifying, None).unwrap();
    assert!(
        ops.iter().any(
            |op| matches!(&op.op.body, Body::Land { after, .. } if after.to_string() == fixture.merged_sha)
        ),
        "expected Body::Land for {}, got {ops:?}",
        fixture.merged_sha
    );
}

#[test]
fn an_unlisted_repo_with_per_repo_flow_config_reconciles_pending_landing() {
    use super::flow_pass_case::REPO;
    use crate::events::{FlowConfig, Runtime, Work};
    use std::collections::BTreeMap;

    let fixture = each_retire_fixture();
    let root = fixture.case.dir.path().to_path_buf();
    let runtime = Runtime {
        listen: "127.0.0.1:0".parse().unwrap(),
        secret_path: fixture.secret_path.clone(),
        repos: vec!["o/keep".parse().unwrap()],
        data: root,
        flow_config: FlowConfig::Each(BTreeMap::from([(
            "o/keep".into(),
            fixture.keep_flow.clone(),
        )])),
        policy: fixture.policy_path.clone(),
        token_command: "true".into(),
        anchor_repo: Some(EACH_ANCHOR.into()),
        worker: "/nonexistent".into(),
        api: "http://127.0.0.1:1".into(),
    };
    let reports = runtime
        .retire_with_github(
            &fixture.case.hub,
            &conary_core::Kept::new(&fixture.ledger),
            &Work { repo: REPO.into() },
        )
        .unwrap();
    assert!(reports.is_empty(), "{reports:?}");
    assert_retired_landed(&fixture);
}

#[test]
fn an_unlisted_repo_with_per_repo_flow_config_falls_back_to_started_config() {
    use super::flow_pass_case::REPO;
    use crate::events::{Live, Work};
    use serde_json::json;

    let fixture = each_retire_fixture();
    let root = fixture.case.dir.path();
    let repo: conary_core::op::Repo = REPO.parse().unwrap();
    std::fs::remove_file(crate::flow::persist::dir(root, &repo).join("retire.json")).unwrap();

    let events_path = root.join("events.json");
    let write_events = |repos: serde_json::Value, flow_config: serde_json::Value| {
        let doc = json!({
            "listen": "127.0.0.1:8090",
            "secret_path": fixture.secret_path,
            "repos": repos,
            "data": root,
            "flow_config": flow_config,
            "policy": fixture.policy_path,
            "token_command": "true",
            "anchor_repo": EACH_ANCHOR,
            "worker": "/nonexistent",
            "api": "http://127.0.0.1:1",
        });
        std::fs::write(&events_path, doc.to_string()).unwrap();
    };
    write_events(
        json!([REPO, "o/keep"]),
        json!({REPO: fixture.retired_flow, "o/keep": fixture.keep_flow}),
    );
    let live = Live::open(&events_path).unwrap();
    write_events(json!(["o/keep"]), json!({"o/keep": fixture.keep_flow}));

    let reports = live
        .retire_with_github(
            &fixture.case.hub,
            &conary_core::Kept::new(&fixture.ledger),
            &Work { repo: REPO.into() },
        )
        .unwrap();
    assert!(reports.is_empty(), "{reports:?}");
    assert_retired_landed(&fixture);
}

#[cfg(target_os = "linux")]
#[test]
fn queue_open_fails_closed_when_machine_pause_watch_cannot_start() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let flow = root.join("flow");
    std::fs::create_dir(&flow).unwrap();
    std::fs::set_permissions(&flow, std::fs::Permissions::from_mode(0o000)).unwrap();
    let privileged = std::fs::read_dir(&flow).is_ok();
    let opened = Queue::open(root);
    std::fs::set_permissions(&flow, std::fs::Permissions::from_mode(0o700)).unwrap();

    if !privileged {
        let err = match opened {
            Ok(_) => panic!("Queue::open succeeded without machine-pause watch"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("machine's pause"), "{err}");
    } else {
        drop(opened.unwrap());
    }

    drop(Queue::open(root).unwrap());
}

#[test]
fn an_unlisted_repo_reconciles_pending_landing_when_anchor_repo_is_cleared_live() {
    use super::flow_pass_case::REPO;
    use crate::events::{Live, Work};
    use serde_json::json;

    let fixture = each_retire_fixture();
    let root = fixture.case.dir.path();
    let events_path = root.join("events.json");
    let write_events =
        |repos: serde_json::Value, flow_config: serde_json::Value, anchor_repo: Option<&str>| {
            let doc = json!({
                "listen": "127.0.0.1:8090",
                "secret_path": fixture.secret_path,
                "repos": repos,
                "data": root,
                "flow_config": flow_config,
                "policy": fixture.policy_path,
                "token_command": "true",
                "anchor_repo": anchor_repo,
                "worker": "/nonexistent",
                "api": "http://127.0.0.1:1",
            });
            std::fs::write(&events_path, doc.to_string()).unwrap();
        };
    write_events(
        json!([REPO, "o/keep"]),
        json!(fixture.retired_flow),
        Some(EACH_ANCHOR),
    );
    let live = Live::open(&events_path).unwrap();
    write_events(json!(["o/keep"]), json!(fixture.keep_flow), None);

    let reports = live
        .retire_with_github(
            &fixture.case.hub,
            &conary_core::Kept::new(&fixture.ledger),
            &Work { repo: REPO.into() },
        )
        .unwrap();
    assert!(reports.is_empty(), "{reports:?}");
    assert_retired_landed(&fixture);
}

#[test]
fn an_unlisted_repo_reconciles_pending_landing_using_remembered_anchor_after_restart() {
    use super::flow_pass_case::REPO;
    use crate::events::{Live, Work};
    use serde_json::json;

    let fixture = each_retire_fixture();
    let root = fixture.case.dir.path();
    let repo: conary_core::op::Repo = REPO.parse().unwrap();
    std::fs::remove_file(crate::flow::persist::dir(root, &repo).join("retire.json")).unwrap();

    crate::flow::remember_anchor(root, &repo, EACH_ANCHOR).unwrap();
    let after_anchor = crate::flow::retire::remembered(root, &repo)
        .unwrap()
        .unwrap();
    assert!(after_anchor.flow.is_none());
    assert_eq!(after_anchor.anchor_repo.as_deref(), Some(EACH_ANCHOR));

    {
        let data = Data::open(root, &repo).unwrap();
        crate::flow::retire::remember(&data, &fixture.case.config.settings).unwrap();
    }
    let after_flow = crate::flow::retire::remembered(root, &repo)
        .unwrap()
        .unwrap();
    assert!(after_flow.flow.is_some());
    assert_eq!(after_flow.anchor_repo.as_deref(), Some(EACH_ANCHOR));

    let events_path = root.join("events.json");
    let doc = json!({
        "listen": "127.0.0.1:8090",
        "secret_path": fixture.secret_path,
        "repos": ["o/keep"],
        "data": root,
        "flow_config": {"o/keep": fixture.keep_flow},
        "policy": fixture.policy_path,
        "token_command": "true",
        "anchor_repo": null,
        "worker": "/nonexistent",
        "api": "http://127.0.0.1:1",
    });
    std::fs::write(&events_path, doc.to_string()).unwrap();
    let live = Live::open(&events_path).unwrap();

    let reports = live
        .retire_with_github(
            &fixture.case.hub,
            &conary_core::Kept::new(&fixture.ledger),
            &Work { repo: REPO.into() },
        )
        .unwrap();
    assert!(reports.is_empty(), "{reports:?}");
    assert_retired_landed(&fixture);
}

#[test]
fn a_legacy_retire_state_with_string_accounts_falls_back_for_reconciliation_and_keeps_anchor() {
    use super::flow_pass_case::REPO;
    use crate::events::{Live, Work};
    use serde_json::json;

    let fixture = each_retire_fixture();
    let root = fixture.case.dir.path();
    let repo: conary_core::op::Repo = REPO.parse().unwrap();
    let retire_path = crate::flow::persist::dir(root, &repo).join("retire.json");
    std::fs::write(
        &retire_path,
        json!({
            "flow": {
                "flow_authors": [crate::sim::STEWARD],
                "review_authors": ["reviewer[bot]"],
            },
            "anchor_repo": EACH_ANCHOR,
        })
        .to_string(),
    )
    .unwrap();

    let saved = crate::flow::retire::remembered(root, &repo)
        .unwrap()
        .unwrap();
    assert_eq!(saved.anchor_repo.as_deref(), Some(EACH_ANCHOR));
    let flow = saved.flow.as_ref().unwrap();
    assert!(flow.flow_authors.accounts.is_empty());
    assert!(flow.flow_authors.has_legacy());
    assert!(flow.review_authors.accounts.is_empty());
    assert!(flow.review_authors.has_legacy());

    crate::flow::remember_anchor(root, &repo, "conary-test/other-ledger").unwrap();
    let reanchored = crate::flow::retire::remembered(root, &repo)
        .unwrap()
        .unwrap();
    assert_eq!(
        reanchored.anchor_repo.as_deref(),
        Some("conary-test/other-ledger")
    );
    assert!(reanchored.flow.as_ref().unwrap().flow_authors.has_legacy());
    crate::flow::remember_anchor(root, &repo, EACH_ANCHOR).unwrap();

    let events_path = root.join("events.json");
    let write_events = |repos: serde_json::Value, flow_config: serde_json::Value| {
        let doc = json!({
            "listen": "127.0.0.1:8090",
            "secret_path": fixture.secret_path,
            "repos": repos,
            "data": root,
            "flow_config": flow_config,
            "policy": fixture.policy_path,
            "token_command": "true",
            "anchor_repo": null,
            "worker": "/nonexistent",
            "api": "http://127.0.0.1:1",
        });
        std::fs::write(&events_path, doc.to_string()).unwrap();
    };
    write_events(
        json!([REPO, "o/keep"]),
        json!({REPO: fixture.retired_flow, "o/keep": fixture.keep_flow}),
    );
    let live = Live::open(&events_path).unwrap();
    write_events(json!(["o/keep"]), json!({"o/keep": fixture.keep_flow}));

    let reports = live
        .retire_with_github(
            &fixture.case.hub,
            &conary_core::Kept::new(&fixture.ledger),
            &Work { repo: REPO.into() },
        )
        .unwrap();
    assert!(reports.is_empty(), "{reports:?}");
    assert_retired_landed(&fixture);
}

#[test]
fn a_legacy_retire_state_without_fallback_cleans_up_statuses_and_upgrades_on_live_remember() {
    use super::flow_pass_case::{Case, REPO};
    use crate::events::{FlowConfig, Runtime, Work};
    use serde_json::json;
    use std::collections::BTreeMap;

    let case = Case::new();
    let root = case.dir.path();
    let repo: conary_core::op::Repo = REPO.parse().unwrap();
    crate::flow::Write::status(&case.hub, REPO, &super::head(3), true, "settled").unwrap();
    {
        let data = Data::open(root, &repo).unwrap();
        let mut record = Record::default();
        record.cleanup.insert(super::head(3));
        data.save(3, &record).unwrap();
    }
    let retire_path = crate::flow::persist::dir(root, &repo).join("retire.json");
    std::fs::write(
        &retire_path,
        json!({
            "flow": {
                "flow_authors": [crate::sim::STEWARD],
                "review_authors": [],
            },
            "anchor_repo": EACH_ANCHOR,
        })
        .to_string(),
    )
    .unwrap();

    let policy_path = root.join("policy.json");
    let secret_path = root.join("secret");
    let keep_flow = root.join("keep-flow.json");
    std::fs::write(&policy_path, "{}").unwrap();
    std::fs::write(&secret_path, b"s").unwrap();
    std::fs::write(&keep_flow, "{}").unwrap();

    let runtime = Runtime {
        listen: "127.0.0.1:0".parse().unwrap(),
        secret_path,
        repos: vec!["o/keep".parse().unwrap()],
        data: root.to_path_buf(),
        flow_config: FlowConfig::Each(BTreeMap::from([("o/keep".into(), keep_flow)])),
        policy: policy_path,
        token_command: "true".into(),
        anchor_repo: None,
        worker: "/nonexistent".into(),
        api: "http://127.0.0.1:1".into(),
    };
    let reports = runtime
        .retire_with_github(
            &case.hub,
            &conary_core::Kept::new(&root.join("ledger")),
            &Work { repo: REPO.into() },
        )
        .unwrap();
    assert!(reports.is_empty(), "{reports:?}");
    assert!(Data::read(root, &repo, 3).unwrap().cleanup.is_empty());
    let settled: Vec<_> = crate::api::Source::statuses(&case.hub, REPO, &super::head(3))
        .unwrap()
        .into_iter()
        .filter(|s| s.context == crate::flow::SETTLED)
        .collect();
    assert_eq!(settled.first().map(|s| s.state.as_str()), Some("pending"));

    {
        let data = Data::open(root, &repo).unwrap();
        crate::flow::retire::remember(&data, &case.config.settings).unwrap();
    }
    let upgraded = crate::flow::retire::remembered(root, &repo)
        .unwrap()
        .unwrap();
    let flow = upgraded.flow.as_ref().unwrap();
    assert!(!flow.flow_authors.has_legacy());
    assert!(!flow.flow_authors.accounts.is_empty());
    assert_eq!(
        flow.flow_authors.accounts,
        case.config.settings.flow_authors
    );
    assert_eq!(upgraded.anchor_repo.as_deref(), Some(EACH_ANCHOR));

    for bad in [
        json!({"flow": {"flow_authors": [{"login": crate::sim::STEWARD}]}}),
        json!({"flow": {"flow_authors": [123]}}),
    ] {
        std::fs::write(&retire_path, bad.to_string()).unwrap();
        assert!(
            crate::flow::retire::remembered(root, &repo).is_err(),
            "malformed retire.json must still fail: {bad}"
        );
    }
}
