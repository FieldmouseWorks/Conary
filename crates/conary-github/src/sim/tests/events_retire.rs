//! A repository taken off conaryd's list retires: its pass drains its
//! local workers and live permissions before it lets go, and reconciles a
//! landing it left pending, under the machine's pause or not.
use super::events_pause::{kick, pause};
use crate::events::Queue;
use crate::flow::Record;
use crate::flow::persist::Data;
use std::sync::Arc;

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

    let events_path = root.join("events-config.json");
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

#[test]
fn an_unlisted_repo_reconciles_pending_landing_when_anchor_repo_is_cleared_live() {
    use super::flow_pass_case::REPO;
    use crate::events::{Live, Work};
    use serde_json::json;

    let fixture = each_retire_fixture();
    let root = fixture.case.dir.path();
    let events_path = root.join("events-config.json");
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

    let events_path = root.join("events-config.json");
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

    let events_path = root.join("events-config.json");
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
