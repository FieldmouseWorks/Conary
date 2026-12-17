//! A repository taken off conaryd's list retires, and reconciles a landing
//! it left pending, under the machine's pause or not. Its draining of local
//! workers and live permissions, over a GitHub answering HTTP, is
//! conary-github's to test (`events/tests/events_retire.rs`).
use crate::flow::Record;
use crate::flow::persist::Data;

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
    crate::flow::Write::status(
        &case.hub,
        REPO,
        &super::head(3),
        crate::flow::SETTLED,
        true,
        "settled",
    )
    .unwrap();
    {
        let data = Data::open(root, &repo).unwrap();
        let mut record = Record::default();
        record.cleanup.insert(crate::flow::Grant::new(
            super::head(3),
            crate::flow::SETTLED,
        ));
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

#[test]
fn a_retired_repo_without_pending_landings_never_takes_the_ledger_writer_lock() {
    use super::flow_pass_case::{Case, REPO};
    use crate::anchor;
    use crate::events::{FlowConfig, Runtime, Work};
    use crate::sim::{Call, unblocked};
    use conary_core::log;
    use std::collections::BTreeMap;

    unblocked(120, || {
        let case = Case::new();
        let root = case.dir.path();
        let repo: conary_core::op::Repo = REPO.parse().unwrap();
        let ledger = root.join("ledger");
        anchor::init(&ledger, &log::key_path(&ledger), &case.hub, EACH_ANCHOR).unwrap();
        let refs_before = case.hub.count(Call::Ref);
        let sets_before = case.hub.count(Call::SetRef);

        crate::flow::Write::status(
            &case.hub,
            REPO,
            &super::head(3),
            crate::flow::SETTLED,
            true,
            "settled",
        )
        .unwrap();
        {
            let data = Data::open(root, &repo).unwrap();
            let mut record = Record::default();
            record.live.insert(crate::flow::Grant::new(
                super::head(3),
                crate::flow::SETTLED,
            ));
            data.save(3, &record).unwrap();
            crate::flow::retire::remember(&data, &case.config.settings).unwrap();
        }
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
            anchor_repo: Some(EACH_ANCHOR.into()),
            worker: "/nonexistent".into(),
            api: "http://127.0.0.1:1".into(),
        };

        // Hold the exclusive ledger writer lock while retiring a repo with
        // status cleanup only (no pending landing).
        let _held = log::Lock::take(&ledger).unwrap();
        let reports = runtime
            .retire_with_github(
                &case.hub,
                &conary_core::Kept::new(&ledger),
                &Work { repo: REPO.into() },
            )
            .unwrap();
        assert!(reports.is_empty(), "{reports:?}");
        assert!(Data::read(root, &repo, 3).unwrap().cleanup.is_empty());
        assert_eq!(case.hub.count(Call::Ref), refs_before);
        assert_eq!(case.hub.count(Call::SetRef), sets_before);
    });
}

#[test]
fn a_retired_repo_with_pending_landing_publishes_and_releases_before_status_cleanup() {
    use super::flow_pass_case::REPO;
    use crate::anchor;
    use crate::events::{FlowConfig, Runtime, Work};
    use crate::sim::{Call, unblocked};
    use conary_core::op::{Actor, ActorKind, Body};
    use conary_core::{ChangeId, log};
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::rc::Rc;

    unblocked(120, || {
        let fixture = each_retire_fixture();
        let root = fixture.case.dir.path();
        let repo: conary_core::op::Repo = REPO.parse().unwrap();

        // Add PR 4 with only a live settled status to revoke (no pending landing).
        fixture.case.hub.pr(REPO, 4, &super::head(4));
        crate::flow::Write::status(
            &fixture.case.hub,
            REPO,
            &super::head(4),
            crate::flow::SETTLED,
            true,
            "settled",
        )
        .unwrap();
        {
            let data = Data::open(root, &repo).unwrap();
            let mut record = Record::default();
            record.live.insert(crate::flow::Grant::new(
                super::head(4),
                crate::flow::SETTLED,
            ));
            data.save(4, &record).unwrap();
        }

        // During PR 4's status cleanup (`FlowStatus`), another writer must be
        // able to open, record, and publish freely, AND PR 3's landing must
        // already be anchored.
        let ran = Rc::new(Cell::new(false));
        let landed_already_anchored = Rc::new(Cell::new(false));
        let (ran_flag, anchored_flag, at, verifying, merged_sha) = (
            Rc::clone(&ran),
            Rc::clone(&landed_already_anchored),
            fixture.ledger.clone(),
            fixture.verifying,
            fixture.merged_sha.clone(),
        );
        fixture
            .case
            .hub
            .race(Call::FlowStatus.repo(REPO).with(&super::head(4)), move |hub| {
                let verified = anchor::verify(&at, &verifying, hub, EACH_ANCHOR).unwrap();
                let ops = log::read(&at, &verifying, None).unwrap();
                let has_land = ops.iter().any(|op| {
                    matches!(&op.op.body, Body::Land { after, .. } if after.to_string() == merged_sha)
                });
                anchored_flag.set(verified.is_some() && has_land);
                let key = log::load_signing_key(&log::key_path(&at)).unwrap();
                let mut other = anchor::open(&at, key, hub, EACH_ANCHOR).unwrap();
                other
                    .store
                    .record(Body::Observe {
                        change: ChangeId::new().unwrap(),
                        repo: "conary-test/other".parse().unwrap(),
                        pr: 99,
                        author: Actor {
                            kind: ActorKind::Person,
                            login: "someone".into(),
                            id: None,
                            session: None,
                        },
                    })
                    .unwrap();
                other.publish(hub).unwrap();
                ran_flag.set(true);
            });

        let runtime = Runtime {
            listen: "127.0.0.1:0".parse().unwrap(),
            secret_path: fixture.secret_path.clone(),
            repos: vec!["o/keep".parse().unwrap()],
            data: root.to_path_buf(),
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
        assert!(ran.get(), "concurrent writer ran during status cleanup");
        assert!(
            landed_already_anchored.get(),
            "PR 3 landing was anchored before PR 4 status cleanup"
        );
        assert_retired_landed(&fixture);
        assert!(Data::read(root, &repo, 4).unwrap().cleanup.is_empty());
    });
}

/// conaryd with only `o/keep` listed: `fixture`'s repository retires.
fn keep_runtime(fixture: &PendingLandingFixture) -> crate::events::Runtime {
    use crate::events::{FlowConfig, Runtime};
    use std::collections::BTreeMap;

    Runtime {
        listen: "127.0.0.1:0".parse().unwrap(),
        secret_path: fixture.secret_path.clone(),
        repos: vec!["o/keep".parse().unwrap()],
        data: fixture.case.dir.path().to_path_buf(),
        flow_config: FlowConfig::Each(BTreeMap::from([(
            "o/keep".into(),
            fixture.keep_flow.clone(),
        )])),
        policy: fixture.policy_path.clone(),
        token_command: "true".into(),
        anchor_repo: Some(EACH_ANCHOR.into()),
        worker: "/nonexistent".into(),
        api: "http://127.0.0.1:1".into(),
    }
}

#[test]
fn a_retirement_retry_flushes_unpublished_ops_after_reconcile_cleared_landing() {
    use super::flow_pass_case::REPO;
    use crate::events::Work;

    let fixture = each_retire_fixture();
    let runtime = keep_runtime(&fixture);
    let kept = conary_core::Kept::new(&fixture.ledger);

    // First retirement pass: `reconcile` appends `Land` and clears
    // `record.landing`, then `anchored.publish` fails on `SetRef`.
    fixture
        .case
        .hub
        .fail(crate::sim::Call::SetRef.repo(EACH_ANCHOR));
    let _ = runtime
        .retire_with_github(&fixture.case.hub, &kept, &Work { repo: REPO.into() })
        .unwrap_err();

    let public = conary_core::log::load_public_key(&conary_core::log::public_path(
        &conary_core::log::key_path(&fixture.ledger),
    ))
    .unwrap();
    let head = kept
        .read(&public)
        .unwrap()
        .head()
        .expect("land op appended");
    assert_ne!(
        conary_core::log::load_anchor(&fixture.ledger)
            .unwrap()
            .map(|a| a.op),
        Some(head)
    );

    // Second retirement pass: `local.needs_remote` is now false, yet
    // retirement detects the unpublished op and flushes the anchor.
    fixture.case.hub.heal(crate::sim::Call::SetRef);
    let reports = runtime
        .retire_with_github(&fixture.case.hub, &kept, &Work { repo: REPO.into() })
        .unwrap();
    assert!(reports.is_empty(), "{reports:?}");
    let ops = conary_core::log::read(&fixture.ledger, &public, None).unwrap();
    assert_eq!(
        crate::anchor::verify(&fixture.ledger, &public, &fixture.case.hub, EACH_ANCHOR).unwrap(),
        Some(conary_core::log::Anchor {
            seq: ops.len(),
            op: head,
        })
    );
    assert_retired_landed(&fixture);
}

// A retirement whose publish meets GitHub's limit leaves its landing ahead
// of the anchor, and the next past the limit publishes it as it drains.
// With nothing left to drain, a retirement still publishes ops a limited or
// failed publish left ahead of the anchor (another repository's, here), and
// one in step with the anchor takes no lock.
#[test]
fn a_limited_retirement_leaves_its_ops_for_the_next_to_publish() {
    use super::flow_pass_case::REPO;
    use super::flow_pass_lock::{ahead, published};
    use crate::events::Work;
    use crate::sim::Call;
    use conary_core::log;

    crate::sim::unblocked(120, || {
        let fixture = each_retire_fixture();
        let hub = &fixture.case.hub;
        let runtime = keep_runtime(&fixture);
        let kept = conary_core::Kept::new(&fixture.ledger);
        let work = Work { repo: REPO.into() };
        let repo: conary_core::op::Repo = REPO.parse().unwrap();

        hub.limit(Call::SetRef.repo(EACH_ANCHOR), Some(60));
        runtime.retire_with_github(hub, &kept, &work).unwrap_err();
        assert!(crate::flow::Read::limited(hub).is_some());
        let head = ahead(&fixture.ledger, &kept);

        hub.heal(Call::SetRef);
        hub.new_pass();
        let reports = runtime.retire_with_github(hub, &kept, &work).unwrap();
        assert!(reports.is_empty(), "{reports:?}");
        published(&fixture.ledger, hub, EACH_ANCHOR, head);
        assert_retired_landed(&fixture);

        // Another writer's op, its publish lost: nothing of the retired
        // repository's is left to drain.
        let key = log::load_signing_key(&log::key_path(&fixture.ledger)).unwrap();
        let mut other = crate::anchor::open(&fixture.ledger, key, hub, EACH_ANCHOR).unwrap();
        other
            .store
            .record(conary_core::op::Body::Observe {
                change: conary_core::ChangeId::new().unwrap(),
                repo: "conary-test/other".parse().unwrap(),
                pr: 1,
                author: conary_core::op::Actor {
                    kind: conary_core::op::ActorKind::Person,
                    login: "someone".into(),
                    id: None,
                    session: None,
                },
            })
            .unwrap();
        drop(other);
        assert!(!crate::flow::pause::vacating(
            fixture.case.dir.path(),
            &repo,
            crate::flow::jobs::now()
        ));
        let head = ahead(&fixture.ledger, &kept);
        let reports = runtime.retire_with_github(hub, &kept, &work).unwrap();
        assert!(reports.is_empty(), "{reports:?}");
        published(&fixture.ledger, hub, EACH_ANCHOR, head);

        let _held = log::Lock::take(&fixture.ledger).unwrap();
        let reports = runtime.retire_with_github(hub, &kept, &work).unwrap();
        assert!(reports.is_empty(), "{reports:?}");

        // In step, it reads nothing more of the repository's either: not
        // even retirement settings it could no longer parse.
        let saved = crate::flow::persist::dir(fixture.case.dir.path(), &repo).join("retire.json");
        std::fs::write(saved, "not json").unwrap();
        let reports = runtime.retire_with_github(hub, &kept, &work).unwrap();
        assert!(reports.is_empty(), "{reports:?}");
    });
}

fn anchor_runtime(root: &std::path::Path, anchor_repo: Option<&str>) -> crate::events::Runtime {
    use crate::events::{FlowConfig, Runtime};

    let policy_path = root.join("policy.json");
    let secret_path = root.join("secret");
    let flow_path = root.join("flow.json");
    if !policy_path.exists() {
        std::fs::write(&policy_path, "{}").unwrap();
    }
    if !secret_path.exists() {
        std::fs::write(&secret_path, b"s").unwrap();
    }
    if !flow_path.exists() {
        std::fs::write(&flow_path, "{}").unwrap();
    }
    Runtime {
        listen: "127.0.0.1:0".parse().unwrap(),
        secret_path,
        repos: vec!["o/keep".parse().unwrap()],
        data: root.to_path_buf(),
        flow_config: FlowConfig::One(flow_path),
        policy: policy_path,
        token_command: "true".into(),
        anchor_repo: anchor_repo.map(ToOwned::to_owned),
        worker: "/nonexistent".into(),
        api: "http://127.0.0.1:1".into(),
    }
}

fn live_with_cleared_anchor(
    root: &std::path::Path,
    initial_anchor: Option<&str>,
) -> crate::events::Live {
    use serde_json::json;

    let policy_path = root.join("policy.json");
    let secret_path = root.join("secret");
    let flow_path = root.join("flow.json");
    if !policy_path.exists() {
        std::fs::write(&policy_path, "{}").unwrap();
    }
    if !secret_path.exists() {
        std::fs::write(&secret_path, b"s").unwrap();
    }
    if !flow_path.exists() {
        std::fs::write(&flow_path, "{}").unwrap();
    }
    let events_path = root.join("events-config.json");
    let write_events = |anchor_repo: Option<&str>| {
        let doc = json!({
            "listen": "127.0.0.1:8090",
            "secret_path": secret_path,
            "repos": ["o/keep"],
            "data": root,
            "flow_config": flow_path,
            "policy": policy_path,
            "token_command": "true",
            "anchor_repo": anchor_repo,
            "worker": "/nonexistent",
            "api": "http://127.0.0.1:1",
        });
        std::fs::write(&events_path, doc.to_string()).unwrap();
    };
    write_events(initial_anchor);
    let live = crate::events::Live::open(&events_path).unwrap();
    write_events(None);
    live
}

fn append_unpublished_op(ledger: &std::path::Path, pr: u64) {
    use conary_core::op::{Actor, ActorKind, Body};
    use conary_core::{ChangeId, Store, log};

    let key = log::load_signing_key(&log::key_path(ledger)).unwrap();
    let anchor = log::load_anchor(ledger).unwrap();
    let mut store = Store::open(log::Lock::take(ledger).unwrap(), key, anchor).unwrap();
    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: "conary-test/other".parse().unwrap(),
            pr,
            author: Actor {
                kind: ActorKind::Person,
                login: "someone".into(),
                id: None,
                session: None,
            },
        })
        .unwrap();
}

fn assert_no_anchor_err<T: std::fmt::Debug>(res: crate::flow::persist::Result<T>) {
    let err = res.unwrap_err();
    assert!(
        err.to_string().contains("no anchor for the op log"),
        "expected LogError::NoAnchor, got: {err}"
    );
}

#[test]
fn pass_with_fails_closed_when_anchor_breaks_mid_pass() {
    use super::flow_pass_case::{Case, REPO};
    use crate::anchor;
    use crate::events::{Queue, Work};
    use crate::sim::Call;
    use conary_core::log;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Arc;

    for corrupt in [false, true] {
        let case = Case::new();
        let root = case.dir.path();
        let ledger = root.join("ledger");
        anchor::init(&ledger, &log::key_path(&ledger), &case.hub, EACH_ANCHOR).unwrap();
        let kept = conary_core::Kept::new(&ledger);
        let queue = Arc::new(Queue::open(root).unwrap());
        let mut runtime = anchor_runtime(root, Some(EACH_ANCHOR));
        std::fs::write(
            root.join("flow.json"),
            serde_json::to_vec(&case.config).unwrap(),
        )
        .unwrap();
        runtime.repos = vec![REPO.parse().unwrap()];
        let work = Work { repo: REPO.into() };

        // Break the anchor during `FlowStatus` and fail the status write so
        // `pass.run_anchored` stops before `scope()` and returns `Ok([report])`;
        // only `flush_unpublished` observes the broken anchor.
        let broke = Rc::new(Cell::new(false));
        let broke_flag = Rc::clone(&broke);
        let at = ledger.clone();
        let on_status = Call::FlowStatus.repo(REPO).with(&super::head(3));
        case.hub.fail(on_status.clone());
        case.hub.race(on_status, move |_| {
            append_unpublished_op(&at, 99);
            let anchor_path = log::anchor_path(&at);
            if corrupt {
                std::fs::write(&anchor_path, "corrupt").unwrap();
            } else {
                std::fs::remove_file(&anchor_path).unwrap();
            }
            broke_flag.set(true);
        });

        assert_no_anchor_err(runtime.pass_with_github(&case.hub, &kept, &work, &queue));
        assert!(broke.get(), "race callback must run");
    }
}

#[test]
fn retire_remote_with_fails_closed_on_missing_or_corrupt_anchor_without_pending_landing() {
    use super::flow_pass_case::{Case, REPO};
    use crate::anchor;
    use crate::events::{Queue, Work};
    use crate::sim::Call;
    use conary_core::log;
    use std::sync::Arc;

    enum Source {
        Runtime,
        Fallback,
        Remembered,
    }

    for source in [Source::Runtime, Source::Fallback, Source::Remembered] {
        for corrupt in [false, true] {
            let case = Case::new();
            let root = case.dir.path();
            let repo: conary_core::op::Repo = REPO.parse().unwrap();
            let ledger = root.join("ledger");
            anchor::init(&ledger, &log::key_path(&ledger), &case.hub, EACH_ANCHOR).unwrap();
            let kept = conary_core::Kept::new(&ledger);
            let queue = Arc::new(Queue::open(root).unwrap());
            let work = Work { repo: REPO.into() };

            // Status cleanup only (no pending landing opens the store).
            crate::flow::Write::status(
                &case.hub,
                REPO,
                &super::head(3),
                crate::flow::SETTLED,
                true,
                "settled",
            )
            .unwrap();
            {
                let data = Data::open(root, &repo).unwrap();
                let mut record = Record::default();
                record.live.insert(crate::flow::Grant::new(
                    super::head(3),
                    crate::flow::SETTLED,
                ));
                data.save(3, &record).unwrap();
            }

            let broke = std::rc::Rc::new(std::cell::Cell::new(false));
            let broke_flag = std::rc::Rc::clone(&broke);
            let at = ledger.clone();
            case.hub.race(
                Call::FlowStatus.repo(REPO).with(&super::head(3)),
                move |_| {
                    append_unpublished_op(&at, 99);
                    let anchor_path = log::anchor_path(&at);
                    if corrupt {
                        std::fs::write(&anchor_path, "corrupt").unwrap();
                    } else {
                        std::fs::remove_file(&anchor_path).unwrap();
                    }
                    broke_flag.set(true);
                },
            );

            match source {
                Source::Runtime => {
                    let runtime = anchor_runtime(root, Some(EACH_ANCHOR));
                    assert_no_anchor_err(runtime.retire_with_github(&case.hub, &kept, &work));
                }
                Source::Fallback => {
                    let live = live_with_cleared_anchor(root, Some(EACH_ANCHOR));
                    assert_no_anchor_err(live.retire_with_github(&case.hub, &kept, &work));
                }
                Source::Remembered => {
                    crate::flow::remember_anchor(root, &repo, EACH_ANCHOR).unwrap();
                    let runtime = anchor_runtime(root, None);
                    assert_no_anchor_err(runtime.retire_with_github(&case.hub, &kept, &work));
                }
            }
            assert!(broke.get(), "race callback must run");

            // Re-seed status cleanup for `retire_with_fallback` (`Runtime::retire` / `Live::work`).
            {
                let data = Data::open(root, &repo).unwrap();
                let mut record = Record::default();
                record.live.insert(crate::flow::Grant::new(
                    super::head(3),
                    crate::flow::SETTLED,
                ));
                data.save(3, &record).unwrap();
            }
            match source {
                Source::Runtime => {
                    let runtime = anchor_runtime(root, Some(EACH_ANCHOR));
                    assert_no_anchor_err(runtime.retire(
                        &crate::sim::Unasked,
                        &kept,
                        &work,
                        &queue,
                        None,
                    ));
                }
                Source::Fallback => {
                    let live = live_with_cleared_anchor(root, Some(EACH_ANCHOR));
                    assert_no_anchor_err(live.work(
                        &crate::sim::Unasked,
                        &kept,
                        &work,
                        &queue,
                        None,
                    ));
                }
                Source::Remembered => {
                    let runtime = anchor_runtime(root, None);
                    assert_no_anchor_err(runtime.retire(
                        &crate::sim::Unasked,
                        &kept,
                        &work,
                        &queue,
                        None,
                    ));
                }
            }
        }
    }
}

fn seed_local_job(root: &std::path::Path, repo: &conary_core::op::Repo) {
    let data = Data::open(root, repo).unwrap();
    let mut record = Record::default();
    record.jobs.push(crate::flow::jobs::Work {
        purpose: crate::flow::jobs::Purpose::Proof,
        job: crate::flow::Job {
            id: "j1".into(),
            revision: crate::flow::Revision::default(),
            state: crate::flow::JobState::Running,
            started: 100,
            repeated: false,
        },
        path: root.join("worker-local"),
        deadline: crate::flow::jobs::now().saturating_add(1_000),
        posted: false,
        recipes: Default::default(),
        tree: None,
        slotless: false,
        sized: None,
        wait_cap: None,
        handed: Vec::new(),
        sent: Default::default(),
    });
    data.save(3, &record).unwrap();
}

#[test]
fn retire_has_unpublished_fails_closed_on_missing_or_corrupt_anchor_when_anchored() {
    use super::flow_pass_case::{Case, REPO};
    use crate::anchor;
    use crate::events::{Queue, Work};
    use conary_core::log;
    use std::sync::Arc;

    enum Source {
        Runtime,
        Fallback,
        Remembered,
    }

    for source in [Source::Runtime, Source::Fallback, Source::Remembered] {
        for corrupt in [false, true] {
            for warm_kept in [false, true] {
                for vacating in [false, true] {
                    let case = Case::new();
                    let root = case.dir.path();
                    let repo: conary_core::op::Repo = REPO.parse().unwrap();
                    let ledger = root.join("ledger");
                    anchor::init(&ledger, &log::key_path(&ledger), &case.hub, EACH_ANCHOR).unwrap();
                    let kept = conary_core::Kept::new(&ledger);
                    if warm_kept {
                        let public =
                            log::load_public_key(&log::public_path(&log::key_path(&ledger)))
                                .unwrap();
                        drop(kept.read(&public).unwrap());
                    }
                    append_unpublished_op(&ledger, 99);
                    let anchor_path = log::anchor_path(&ledger);
                    if corrupt {
                        std::fs::write(&anchor_path, "corrupt").unwrap();
                    } else {
                        std::fs::remove_file(&anchor_path).unwrap();
                    }

                    let queue = Arc::new(Queue::open(root).unwrap());
                    let work = Work { repo: REPO.into() };
                    let reseed = || {
                        if vacating {
                            seed_local_job(root, &repo);
                        }
                    };
                    match source {
                        Source::Runtime => {
                            let runtime = anchor_runtime(root, Some(EACH_ANCHOR));
                            reseed();
                            assert_no_anchor_err(
                                runtime.retire_with_github(&case.hub, &kept, &work),
                            );
                            reseed();
                            assert_no_anchor_err(runtime.retire(
                                &crate::sim::Unasked,
                                &kept,
                                &work,
                                &queue,
                                None,
                            ));
                        }
                        Source::Fallback => {
                            let live = live_with_cleared_anchor(root, Some(EACH_ANCHOR));
                            reseed();
                            assert_no_anchor_err(live.retire_with_github(&case.hub, &kept, &work));
                            reseed();
                            assert_no_anchor_err(live.work(
                                &crate::sim::Unasked,
                                &kept,
                                &work,
                                &queue,
                                None,
                            ));
                        }
                        Source::Remembered => {
                            crate::flow::remember_anchor(root, &repo, EACH_ANCHOR).unwrap();
                            let runtime = anchor_runtime(root, None);
                            reseed();
                            assert_no_anchor_err(
                                runtime.retire_with_github(&case.hub, &kept, &work),
                            );
                            reseed();
                            assert_no_anchor_err(runtime.retire(
                                &crate::sim::Unasked,
                                &kept,
                                &work,
                                &queue,
                                None,
                            ));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn retire_has_unpublished_skips_ledger_without_anchor_repo_and_skips_retire_json_with_fallback() {
    use super::flow_pass_case::{Case, REPO};
    use crate::anchor;
    use crate::events::{Queue, Work};
    use conary_core::log;
    use std::sync::Arc;

    // 1. No anchor_repo in Runtime, RetireFallback, or retire.json: never reads the ledger.
    for with_retire_json in [false, true] {
        for corrupt_ledger in [false, true] {
            for vacating in [false, true] {
                let case = Case::new();
                let root = case.dir.path();
                let repo: conary_core::op::Repo = REPO.parse().unwrap();
                let ledger = root.join("ledger");
                log::load_or_create_key(&log::key_path(&ledger)).unwrap();
                if corrupt_ledger {
                    std::fs::write(log::anchor_path(&ledger), "corrupt").unwrap();
                    std::fs::write(log::log_path(&ledger), "not valid jsonl\n").unwrap();
                }
                if with_retire_json {
                    let data = Data::open(root, &repo).unwrap();
                    crate::flow::retire::remember(&data, &case.config.settings).unwrap();
                }
                let kept = conary_core::Kept::new(&ledger);
                let queue = Arc::new(Queue::open(root).unwrap());
                let work = Work { repo: REPO.into() };
                let runtime = anchor_runtime(root, None);
                let live = live_with_cleared_anchor(root, None);
                let reseed = || {
                    if vacating {
                        seed_local_job(root, &repo);
                    }
                };

                reseed();
                assert!(
                    runtime
                        .retire_with_github(&case.hub, &kept, &work)
                        .unwrap()
                        .is_empty()
                );
                reseed();
                assert!(
                    runtime
                        .retire(&crate::sim::Unasked, &kept, &work, &queue, None)
                        .unwrap()
                        .is_empty()
                );
                reseed();
                assert!(
                    live.retire_with_github(&case.hub, &kept, &work)
                        .unwrap()
                        .is_empty()
                );
                reseed();
                assert!(
                    live.work(&crate::sim::Unasked, &kept, &work, &queue, None)
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }

    // 2. RetireFallback::anchor_repo set and ledger in step: skips parsing retire.json.
    let case = Case::new();
    let root = case.dir.path();
    let repo: conary_core::op::Repo = REPO.parse().unwrap();
    let ledger = root.join("ledger");
    anchor::init(&ledger, &log::key_path(&ledger), &case.hub, EACH_ANCHOR).unwrap();
    let kept = conary_core::Kept::new(&ledger);
    let queue = Arc::new(Queue::open(root).unwrap());
    let work = Work { repo: REPO.into() };
    let live = live_with_cleared_anchor(root, Some(EACH_ANCHOR));
    let saved = crate::flow::persist::dir(root, &repo).join("retire.json");
    std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
    std::fs::write(saved, "not json").unwrap();

    assert!(
        live.retire_with_github(&case.hub, &kept, &work)
            .unwrap()
            .is_empty()
    );
    assert!(
        live.work(&crate::sim::Unasked, &kept, &work, &queue, None)
            .unwrap()
            .is_empty()
    );
}
