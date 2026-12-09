//! Whether a merge was settled is one verdict, whichever writer records it
//! and whatever own contexts it was given: the train's status is never the
//! steward's word on it (Conary#574).
use super::flow_pass_case::{Case, REPO};
use super::flow_pass_lock::{anchored, moves, pass};
use crate::anchor;
use crate::api::Source;
use crate::sim::Call;
use crate::sim::STEWARD;
use crate::train::{CONTEXT, Mark};
use conary_core::log;
use std::cell::RefCell;
use std::rc::Rc;

// PR 3 joins the train on the steward's settled success, the train's newer
// pending standing on its head, and is merged by hand. The flow's pass and a
// sync, told the steward's context alone or the train's too, record the
// same op of that merge: a landing on the head the steward settled.
#[test]
fn a_merge_the_train_was_pending_on_is_one_verdict_for_every_writer() {
    crate::sim::unblocked(120, || {
        let mut c = Case::new();
        c.config.settings.train = true;
        c.clean_review();
        let (ledger, mut a) = anchored(&c);
        assert_eq!(pass(&c, &mut a), None);
        assert!(
            !(a.store.ledger().train(&REPO.parse().unwrap()).unwrap())
                .joined()
                .is_empty()
        );
        let head = super::head(3);
        // The train's pending is the steward's own login's, so a list that
        // holds its context would read it.
        assert_eq!(c.hub.latest(&head), Some(Mark::Waiting));
        assert!(
            c.config
                .settings
                .flow_authors
                .holds(&crate::sim::user(STEWARD))
        );

        // The steward's word stays the settled success: its write to withdraw
        // it fails.
        c.hub.fail(Call::FlowStatus);
        // Merged as the pass comes to read it: the pass records the merge.
        let merged: Rc<RefCell<Option<String>>> = Rc::default();
        let (theirs, at) = (Rc::clone(&merged), head.clone());
        c.hub.race(Call::FlowSnapshot.repo(REPO).pr(3), move |hub| {
            let message = crate::train::Message::new("by hand", 3, []);
            *theirs.borrow_mut() = Some(hub.squash(REPO, 3, &at, &message).unwrap());
        });
        let error = pass(&c, &mut a);
        let after = merged.borrow().clone().expect("PR 3 was merged");
        let flow = moves(ledger.path(), &after);
        assert_eq!(flow, ["land"], "the flow's pass: {error:?}");

        let settings = &c.config.settings;
        let lists = [
            vec![crate::flow::SETTLED.to_owned()],
            vec![crate::flow::SETTLED.to_owned(), CONTEXT.to_owned()],
        ];
        for (own_contexts, at) in lists
            .into_iter()
            .zip(["conary-test/sync", "conary-test/sync-2"])
        {
            // A ledger of its own, anchored apart from the flow's.
            let dir = tempfile::tempdir().unwrap();
            let key = log::key_path(dir.path());
            anchor::init(dir.path(), &key, &c.hub, at).unwrap();
            let signing = log::load_signing_key(&key).unwrap();
            let mut sync = anchor::open(dir.path(), signing, &c.hub, at).unwrap();
            let config = crate::Config {
                own_contexts: own_contexts.clone(),
                ..crate::flow::ledger::config(settings)
            };
            crate::ingest::pull(&mut sync.store, &c.hub, &config, &REPO.parse().unwrap(), 3)
                .unwrap();
            drop(sync);
            assert_eq!(
                moves(dir.path(), &after),
                flow,
                "a sync told {own_contexts:?}"
            );
        }
    });
}

#[test]
fn custom_settled_context_is_posted_ignored_as_ci_and_observed_for_merge_and_train() {
    const CUSTOM: &str = "ci/custom-settled";
    let mut c = Case::new();
    c.config.settings.settled_context = CUSTOM.into();
    c.hub.put_statuses(&super::head(3), serde_json::json!([]));

    // Unsettled pass writes pending under CUSTOM, never `review-settled`.
    c.pass(crate::flow::jobs::now(), false);
    let statuses = c.hub.statuses(REPO, &super::head(3)).unwrap();
    assert!(
        statuses
            .iter()
            .any(|s| s.context == CUSTOM && s.state == "pending"),
        "{statuses:?}"
    );
    assert!(
        !statuses.iter().any(|s| s.context == crate::flow::SETTLED),
        "default settled context must not be posted: {statuses:?}"
    );

    // An external `review-settled` status is treated as normal CI, while CUSTOM is ignored as CI.
    c.clean_review();
    c.hub.put_statuses(
        &super::head(3),
        serde_json::json!([
            {
                "context": "ci/build",
                "state": "success"
            },
            {
                "context": crate::flow::SETTLED,
                "state": "pending",
                "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
            },
            {
                "context": CUSTOM,
                "state": "pending",
                "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
            }
        ]),
    );
    let reports = c.pass(crate::flow::jobs::now() + 1, false);
    let next = reports[0].next.as_ref().unwrap();
    assert_eq!(next.stage, crate::flow::Stage::Ci, "{reports:?}");
    assert!(
        next.description.contains(crate::flow::SETTLED),
        "external pending on old default context must count as CI: {reports:?}"
    );

    // Once CI is green, direct merge posts CUSTOM=success, observes it, and lands into the ledger.
    c.hub.put_statuses(
        &super::head(3),
        serde_json::json!([
            {
                "context": "ci/build",
                "state": "success"
            },
            {
                "context": CUSTOM,
                "state": "pending",
                "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
            }
        ]),
    );
    let reports = c.pass(crate::flow::jobs::now() + 2, false);
    assert_eq!(reports[0].error, None, "{reports:?}");
    assert_eq!(
        reports[0].next.as_ref().unwrap().step,
        crate::flow::Step::Merge,
        "{reports:?}"
    );
    assert!(
        c.hub
            .statuses(REPO, &super::head(3))
            .unwrap()
            .iter()
            .any(|s| s.context == CUSTOM && s.state == "success")
    );
    assert!(
        c.store
            .borrow()
            .ledger()
            .by_pr(&REPO.parse().unwrap(), 3)
            .unwrap()
            .landing
            .is_some(),
        "landing with custom settled_context must record cleanly in the ledger"
    );
}

#[test]
fn custom_settled_context_joins_and_lands_through_the_train() {
    const CUSTOM: &str = "ci/train-settled";
    let mut c = super::flow_pass_train::train_repo();
    c.config.settings.settled_context = CUSTOM.into();
    c.hub.put_statuses(&super::head(3), serde_json::json!([]));
    let (id, commit) = super::flow_pass_train::seated_and_gating(&c);
    assert!(
        c.hub
            .statuses(REPO, &super::head(3))
            .unwrap()
            .iter()
            .any(|s| s.context == CUSTOM && s.state == "success")
    );
    assert!(
        !c.hub
            .statuses(REPO, &super::head(3))
            .unwrap()
            .iter()
            .any(|s| s.context == crate::flow::SETTLED)
    );
    super::flow_pass_train::gate(&c, &commit, "success");
    let reports = c.pass(crate::flow::jobs::now() + 10, false);
    assert_eq!(reports[0].error, None, "{reports:?}");
    assert_eq!(
        c.store
            .borrow()
            .ledger()
            .by_pr(&REPO.parse().unwrap(), 3)
            .unwrap()
            .status(),
        conary_core::ledger::Status::Landed
    );
    assert!(matches!(
        super::flow_pass_train::state(&c, id),
        conary_core::ledger::State::Finished { .. }
    ));
}

#[test]
fn custom_settled_context_respects_status_cap() {
    const CUSTOM: &str = "ci/capped-settled";
    let mut c = Case::new();
    c.config.settings.settled_context = CUSTOM.into();
    c.hub.put_statuses(&super::head(3), serde_json::json!([]));
    c.hub.refuse_status(
        crate::sim::On::from(Call::FlowStatus).with(&super::head(3)),
        422,
        "This SHA and context has reached the maximum number of statuses.",
    );
    let reports = c.pass(crate::flow::jobs::now(), false);
    assert_eq!(reports[0].error, None, "{reports:?}");
    assert!(c.record().is_capped(&super::head(3), CUSTOM));
    assert!(!c.record().is_capped(&super::head(3), crate::flow::SETTLED));
    assert!(!c.record().has_live_head(&super::head(3)));
    assert!(!c.record().has_cleanup_head(&super::head(3)));

    c.clean_review();
    let reports = c.pass(crate::flow::jobs::now() + 1, false);
    assert_eq!(
        reports[0].next.as_ref().unwrap().step,
        crate::flow::Step::Wait { until: None }
    );
    assert_eq!(c.hub.count(Call::Land), 0);
}

#[test]
fn cleanup_revokes_previous_settled_context_after_config_change() {
    const OLD: &str = "ci/old-settled";
    const NEW: &str = "ci/new-settled";
    let mut c = super::flow_pass_train::train_repo();
    c.config.settings.settled_context = OLD.into();
    c.hub.put_statuses(&super::head(3), serde_json::json!([]));

    let (_id, _commit) = super::flow_pass_train::seated_and_gating(&c);
    assert!(
        c.record()
            .live
            .contains(&crate::flow::Grant::new(super::head(3), OLD))
    );

    // Switch settled_context and fail the status write while the pass withdraws
    // the previous seat grant: `(head, OLD)` stays in cleanup, not forgotten.
    c.config.settings.settled_context = NEW.into();
    c.hub.fail(Call::FlowStatus);
    let reports = c.pass(crate::flow::jobs::now() + 5, false);
    assert!(reports[0].error.is_some(), "{reports:?}");
    let mid = c.record();
    assert!(mid.live.is_empty(), "{mid:?}");
    assert!(
        mid.cleanup
            .contains(&crate::flow::Grant::new(super::head(3), OLD)),
        "{mid:?}"
    );
    let old_status = c
        .hub
        .statuses(REPO, &super::head(3))
        .unwrap()
        .into_iter()
        .find(|s| s.context == OLD)
        .unwrap();
    assert_eq!(old_status.state, "success");

    // Once GitHub recovers, cleanup revokes OLD (not just NEW) before clearing `cleanup`.
    c.hub.heal(Call::FlowStatus);
    c.pass(crate::flow::jobs::now() + 6, false);
    assert!(c.record().cleanup.is_empty(), "{:?}", c.record().cleanup);
    let statuses = c.hub.statuses(REPO, &super::head(3)).unwrap();
    assert_eq!(
        statuses
            .iter()
            .find(|s| s.context == OLD)
            .map(|s| s.state.as_str()),
        Some("pending"),
        "{statuses:?}"
    );
}

#[test]
fn legacy_persisted_cleanup_entry_revokes_default_review_settled_after_context_change() {
    const NEW: &str = "ci/new-settled";
    let mut c = Case::new();
    let repo: conary_core::op::Repo = REPO.parse().unwrap();

    // Seed an active `review-settled` = success on GitHub and persist a legacy
    // record whose `cleanup` uses the pre-migration bare-string format.
    c.hub.put_statuses(
        &super::head(3),
        serde_json::json!([
            {
                "context": crate::flow::SETTLED,
                "state": "success",
                "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
            }
        ]),
    );
    let data = crate::flow::Data::open(c.dir.path(), &repo).unwrap();
    data.save(3, &crate::flow::Record::default()).unwrap();
    drop(data);
    let mut legacy = serde_json::to_value(crate::flow::Record::default()).unwrap();
    legacy["cleanup"] = serde_json::json!([super::head(3)]);
    crate::flow::jobs::test_db::corrupt_record(
        c.dir.path(),
        &repo.canonical(),
        3,
        &legacy.to_string(),
    );

    c.config.settings.settled_context = NEW.into();
    c.pass(crate::flow::jobs::now(), false);

    assert!(c.record().cleanup.is_empty(), "{:?}", c.record().cleanup);
    let statuses = c.hub.statuses(REPO, &super::head(3)).unwrap();
    assert_eq!(
        statuses
            .iter()
            .find(|s| s.context == crate::flow::SETTLED)
            .map(|s| s.state.as_str()),
        Some("pending"),
        "legacy cleanup must revoke default `review-settled`: {statuses:?}"
    );
}

#[test]
fn active_revocation_revokes_prior_context_and_cap_preserves_other_contexts() {
    use crate::flow::{
        Data, Grant, Level, Next, Pass, Record, Stage, Step, execute_for_test, read_scope_for_test,
        status,
    };

    const OLD: &str = "ci/old-settled";
    const NEW: &str = "ci/new-settled";
    let mut c = Case::new();
    c.config.settings.settled_context = NEW.into();
    let repo: conary_core::op::Repo = REPO.parse().unwrap();

    // Part A: Active revocation in `execute::act` when `NEW` already reads as
    // `pending` (skip optimization) must still revoke `OLD` from `record.live`.
    c.hub.put_statuses(
        &super::head(3),
        serde_json::json!([
            {
                "context": OLD,
                "state": "success",
                "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
            },
            {
                "context": NEW,
                "state": "pending",
                "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
            }
        ]),
    );
    let data = Data::open(c.dir.path(), &repo).unwrap();
    let pass = Pass {
        config: &c.config,
        policy: &c.policy,
        root: c.dir.path(),
        launcher: &c.deferred,
        now: crate::flow::jobs::now(),
        dry_run: false,
        ledger: None,
    };
    let mut record = Record::default();
    record.live.insert(Grant::new(super::head(3), OLD));
    data.save(3, &record).unwrap();

    let mut store = c.store.borrow_mut();
    let facts =
        read_scope_for_test(&pass, &c.hub, &repo, 3, &record, Some(store.ledger())).unwrap();
    assert_eq!(facts.settled_state.as_deref(), Some("pending"));
    assert!(facts.prior_settled.contains(OLD));
    assert!(
        !facts.checks.iter().any(|check| check.name == OLD),
        "recorded prior settlement context must be excluded from CI checks: {:?}",
        facts.checks
    );

    let mut next = Next {
        stage: Stage::Review,
        step: Step::Wait { until: None },
        description: "Waiting on review".into(),
        wait_until: None,
        overdue_at: None,
        queued: None,
        proof: None,
        deadline: None,
        wait_on: None,
        on_usage: false,
        owner_notice: None,
        switches: Vec::new(),
        priority: Level::Medium,
        degraded: Vec::new(),
        recovery: None,
        owner: None,
    };
    execute_for_test(
        &pass,
        &c.hub,
        &facts,
        &mut next,
        &mut record,
        &data,
        Some(&mut *store),
    )
    .unwrap();
    assert!(!record.has_live_head(&super::head(3)));
    assert!(!record.has_cleanup_head(&super::head(3)));
    assert!(record.settlement_contexts(&super::head(3)).contains(OLD));
    assert_eq!(c.hub.count(Call::FlowStatus), 1);
    assert_eq!(
        c.hub
            .statuses(REPO, &super::head(3))
            .unwrap()
            .iter()
            .find(|s| s.context == OLD)
            .map(|s| s.state.as_str()),
        Some("pending"),
        "active revocation must revoke prior context even when new context already reads pending"
    );

    // Re-reading fresh facts still excludes revoked `OLD` from CI checks, so a
    // subsequent pass completes cleanly with no extra status writes.
    let facts =
        read_scope_for_test(&pass, &c.hub, &repo, 3, &record, Some(store.ledger())).unwrap();
    assert!(!facts.checks.iter().any(|check| check.name == OLD));
    execute_for_test(
        &pass,
        &c.hub,
        &facts,
        &mut next,
        &mut record,
        &data,
        Some(&mut *store),
    )
    .unwrap();
    drop(store);
    assert_eq!(c.hub.count(Call::FlowStatus), 1);

    // Part B: 422 cap on NEW removes only (head, NEW), keeping (head, OLD) queued for cleanup.
    c.hub.put_statuses(
        &super::head(3),
        serde_json::json!([
            {
                "context": OLD,
                "state": "success",
                "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
            },
            {
                "context": NEW,
                "state": "success",
                "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
            }
        ]),
    );
    record.cleanup.insert(Grant::new(super::head(3), OLD));
    record.cleanup.insert(Grant::new(super::head(3), NEW));
    data.save(3, &record).unwrap();

    status::record_cap(
        &c.hub,
        REPO,
        3,
        &super::head(3),
        NEW,
        &c.config.settings.flow_authors,
        &data,
        &mut record,
    )
    .unwrap();
    assert!(record.is_capped(&super::head(3), NEW));
    assert!(!record.is_capped(&super::head(3), OLD));
    assert!(!record.cleanup.contains(&Grant::new(super::head(3), NEW)));
    assert!(record.cleanup.contains(&Grant::new(super::head(3), OLD)));

    // Running a pass drains `(head, OLD)` cleanup to `pending` while leaving capped `NEW` alone.
    drop(data);
    c.pass(crate::flow::jobs::now() + 1, false);
    assert!(c.record().cleanup.is_empty(), "{:?}", c.record().cleanup);
    let statuses = c.hub.statuses(REPO, &super::head(3)).unwrap();
    assert_eq!(
        statuses
            .iter()
            .find(|s| s.context == OLD)
            .map(|s| s.state.as_str()),
        Some("pending"),
        "{statuses:?}"
    );
    assert_eq!(
        statuses
            .iter()
            .find(|s| s.context == NEW)
            .map(|s| s.state.as_str()),
        Some("success"),
        "{statuses:?}"
    );
}

#[test]
fn prior_settlement_context_cap_blocks_grants_after_context_change() {
    use crate::flow::{Data, Grant, Step, status::CAP_WAIT};

    const OLD: &str = "ci/old-settled";
    const NEW: &str = "ci/new-settled";

    // Part A — Direct merge: a head capped on OLD cannot be granted NEW when
    // `settled_context` changes, even after `FlowStatus` heals, until a new commit lands.
    {
        let mut c = Case::new();
        c.clean_review();
        let repo: conary_core::op::Repo = REPO.parse().unwrap();
        c.hub.put_statuses(
            &super::head(3),
            serde_json::json!([
                {"context": "ci/build", "state": "success"},
                {
                    "context": OLD,
                    "state": "success",
                    "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
                },
                {
                    "context": NEW,
                    "state": "pending",
                    "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
                }
            ]),
        );
        {
            let data = Data::open(c.dir.path(), &repo).unwrap();
            let mut rec = data.load(3).unwrap();
            rec.cleanup.insert(Grant::new(super::head(3), OLD));
            data.save(3, &rec).unwrap();
        }
        c.config.settings.settled_context = NEW.into();
        c.hub.refuse_status(
            crate::sim::On::from(Call::FlowStatus).with(&super::head(3)),
            422,
            "This SHA and context has reached the maximum number of statuses.",
        );

        let now = crate::flow::jobs::now();
        let r1 = c.pass(now, false);
        assert_eq!(r1[0].error, None, "{r1:?}");
        let next1 = r1[0].next.as_ref().unwrap();
        assert_eq!(next1.step, Step::Wait { until: None });
        assert_eq!(next1.description, CAP_WAIT);
        let rec = c.record();
        assert!(rec.is_capped(&super::head(3), OLD));
        assert!(rec.is_settlement_capped(&super::head(3)));
        assert!(!rec.is_capped(&super::head(3), NEW));
        assert!(rec.cleanup.is_empty(), "{:?}", rec.cleanup);
        assert_eq!(c.hub.count(Call::Land), 0);

        // Heal FlowStatus and remove NEW from GitHub so NEW has never been capped
        // or written: prior settlement cap on OLD must still block NEW on live
        // and dry-run passes.
        c.hub.heal(Call::FlowStatus);
        c.hub.put_statuses(
            &super::head(3),
            serde_json::json!([
                {"context": "ci/build", "state": "success"},
                {
                    "context": OLD,
                    "state": "success",
                    "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
                }
            ]),
        );
        for (offset, dry_run) in [(1, false), (2, true)] {
            let reports = c.pass(now + offset, dry_run);
            assert_eq!(reports[0].error, None, "{reports:?}");
            let next = reports[0].next.as_ref().unwrap();
            assert_eq!(next.step, Step::Wait { until: None });
            assert_eq!(next.description, CAP_WAIT);
        }
        assert_eq!(c.hub.count(Call::Land), 0);
        let statuses = c.hub.statuses(REPO, &super::head(3)).unwrap();
        assert!(
            !statuses
                .iter()
                .any(|s| s.context == NEW && s.state == "success"),
            "NEW must not be granted while OLD success cannot be revoked: {statuses:?}"
        );
        assert_eq!(
            statuses
                .iter()
                .find(|s| s.context == OLD)
                .map(|s| s.state.as_str()),
            Some("success")
        );

        // Pushing a new commit lifts the settlement cap cleanly.
        c.hub.push(REPO, 3, &super::head(4));
        c.hub.refresh_flow(REPO, 3);
        c.good_ci(&super::head(4));
        c.clean_review();
        let r4 = c.pass(now + 3, false);
        assert_eq!(r4[0].error, None, "{r4:?}");
        assert_eq!(r4[0].next.as_ref().unwrap().step, Step::Merge, "{r4:?}");
        assert_eq!(c.hub.count(Call::Land), 1);
        assert!(
            c.hub
                .statuses(REPO, &super::head(4))
                .unwrap()
                .iter()
                .any(|s| s.context == NEW && s.state == "success")
        );
    }

    // Part B — Train seating/renewal: a seat granted under OLD whose revoke hits
    // 422 leaves the train and stays blocked even after `settled_context` changes to NEW.
    {
        let mut c = super::flow_pass_train::train_repo();
        c.config.settings.settled_context = OLD.into();
        c.hub.put_statuses(&super::head(3), serde_json::json!([]));
        let (_id, _commit) = super::flow_pass_train::seated_and_gating(&c);

        c.hub.post_status(
            &super::head(3),
            serde_json::json!({
                "context": NEW,
                "state": "pending",
                "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
            }),
        );
        c.config.settings.settled_context = NEW.into();
        c.hub.refuse_status(
            crate::sim::On::from(Call::FlowStatus).with(&super::head(3)),
            422,
            "This SHA and context has reached the maximum number of statuses.",
        );

        let now = crate::flow::jobs::now();
        let r1 = c.pass(now + 5, false);
        assert_eq!(r1[0].error, None, "{r1:?}");
        assert_eq!(super::flow_pass_train::joined(&c), 0);
        assert!(c.record().live.is_empty());
        assert!(c.record().cleanup.is_empty());
        assert!(c.record().is_capped(&super::head(3), OLD));
        assert!(!c.record().is_capped(&super::head(3), NEW));
        assert!(c.record().is_settlement_capped(&super::head(3)));

        c.hub.heal(Call::FlowStatus);
        c.hub.put_statuses(
            &super::head(3),
            serde_json::json!([
                {
                    "context": OLD,
                    "state": "success",
                    "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
                }
            ]),
        );
        let r2 = c.pass(now + 6, false);
        assert_eq!(r2[0].error, None, "{r2:?}");
        let next2 = r2[0].next.as_ref().unwrap();
        assert_eq!(next2.step, Step::Wait { until: None });
        assert_eq!(next2.description, CAP_WAIT);
        assert_eq!(super::flow_pass_train::joined(&c), 0);
        assert!(
            !c.hub
                .statuses(REPO, &super::head(3))
                .unwrap()
                .iter()
                .any(|s| s.context == NEW && s.state == "success")
        );
    }
}

#[test]
fn train_context_cap_stays_independent_of_settlement_cap() {
    use crate::flow::{Data, Step, status};

    const NEW: &str = "ci/new-settled";

    // Part A — Direct merge still grants NEW and lands when only `conary/train` is capped.
    {
        let mut c = Case::new();
        c.clean_review();
        c.config.settings.settled_context = NEW.into();
        c.hub.put_statuses(
            &super::head(3),
            serde_json::json!([{"context": "ci/build", "state": "success"}]),
        );
        {
            let repo: conary_core::op::Repo = REPO.parse().unwrap();
            let data = Data::open(c.dir.path(), &repo).unwrap();
            let mut rec = data.load(3).unwrap();
            status::record_cap(
                &c.hub,
                REPO,
                3,
                &super::head(3),
                CONTEXT,
                &c.config.settings.flow_authors,
                &data,
                &mut rec,
            )
            .unwrap();
        }
        assert!(c.record().is_capped(&super::head(3), CONTEXT));
        assert!(!c.record().is_settlement_capped(&super::head(3)));

        let reports = c.pass(crate::flow::jobs::now(), false);
        assert_eq!(reports[0].error, None, "{reports:?}");
        assert_eq!(reports[0].next.as_ref().unwrap().step, Step::Merge);
        assert_eq!(c.hub.count(Call::Land), 1);
        assert!(
            c.hub
                .statuses(REPO, &super::head(3))
                .unwrap()
                .iter()
                .any(|s| s.context == NEW && s.state == "success")
        );
    }

    // Part B — Joining the train is still blocked when only `conary/train` is capped.
    {
        let mut c = super::flow_pass_train::train_repo();
        c.config.settings.settled_context = NEW.into();
        c.hub.put_statuses(&super::head(3), serde_json::json!([]));
        {
            let repo: conary_core::op::Repo = REPO.parse().unwrap();
            let data = Data::open(c.dir.path(), &repo).unwrap();
            let mut rec = data.load(3).unwrap();
            status::record_cap(
                &c.hub,
                REPO,
                3,
                &super::head(3),
                CONTEXT,
                &c.config.settings.flow_authors,
                &data,
                &mut rec,
            )
            .unwrap();
        }
        assert!(c.record().is_capped(&super::head(3), CONTEXT));
        assert!(!c.record().is_settlement_capped(&super::head(3)));

        let reports = c.pass(crate::flow::jobs::now(), false);
        assert_eq!(reports[0].error, None, "{reports:?}");
        let next = reports[0].next.as_ref().unwrap();
        assert_eq!(next.step, Step::Wait { until: None });
        assert_eq!(next.description, status::CAP_WAIT);
        assert_eq!(super::flow_pass_train::joined(&c), 0);
    }
}

#[test]
fn revoked_prior_settled_context_is_excluded_from_ci_and_allows_settling() {
    use crate::flow::{Data, Grant, Pass, Stage, Step, read_scope_for_test};

    const OLD: &str = "ci/old-settled";
    const NEW: &str = "ci/new-settled";

    // Part A — `require_ci = false` (no external CI): after `OLD` is granted
    // and `settled_context` changes to `NEW`, cleanup revokes `OLD` to `pending`,
    // clears `cleanup`, persists `OLD` in `settled_contexts`, and never treats
    // revoked `OLD` as `Ci::Pending` — even across a record reload/restart —
    // before settling under `NEW` and landing when CI is green.
    {
        let mut c = Case::new();
        c.config.settings.require_ci = false;
        c.config.settings.settled_context = NEW.into();
        c.hub.flow_review(REPO, 3, crate::flow::Verdict::Running, 1);
        c.hub.put_statuses(
            &super::head(3),
            serde_json::json!([
                {
                    "context": OLD,
                    "state": "success",
                    "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
                }
            ]),
        );
        let repo: conary_core::op::Repo = REPO.parse().unwrap();
        {
            let data = Data::open(c.dir.path(), &repo).unwrap();
            let mut rec = data.load(3).unwrap();
            rec.live.insert(Grant::new(super::head(3), OLD));
            data.save(3, &rec).unwrap();
        }

        // Pass 1 revokes `OLD` to `pending`, empties `live`/`cleanup`, and records
        // `OLD` in `settled_contexts` without blocking in `Stage::Ci`.
        let now = crate::flow::jobs::now();
        let r1 = c.pass(now, false);
        assert_eq!(r1[0].error, None, "{r1:?}");
        let rec = c.record();
        assert!(rec.live.is_empty(), "{rec:?}");
        assert!(rec.cleanup.is_empty(), "{rec:?}");
        assert!(rec.settlement_contexts(&super::head(3)).contains(OLD));
        assert_eq!(
            r1[0].next.as_ref().unwrap().stage,
            Stage::Review,
            "revoked OLD must not block in Stage::Ci: {r1:?}"
        );
        let statuses = c.hub.statuses(REPO, &super::head(3)).unwrap();
        assert_eq!(
            statuses
                .iter()
                .find(|s| s.context == OLD)
                .map(|s| s.state.as_str()),
            Some("pending")
        );

        // Reload Record fresh from disk after `cleanup` emptied; with clean
        // review, no external check runs, and `require_ci = false`, CI stays
        // `Ci::Green` (advancing to `Step::Merge`, never `Stage::Ci`) and
        // `has_ci` remains false despite revoked `OLD = pending`.
        c.clean_review_at(2);
        c.hub.put_checks(&super::head(3), serde_json::json!([]));
        let reloaded = Data::read(c.dir.path(), &repo, 3).unwrap();
        let mut no_ci_config = c.config.clone();
        no_ci_config.evidence = None;
        let pass = Pass {
            config: &no_ci_config,
            policy: &c.policy,
            root: c.dir.path(),
            launcher: &c.deferred,
            now: now + 1,
            dry_run: false,
            ledger: None,
        };
        let store = c.store.borrow();
        let facts =
            read_scope_for_test(&pass, &c.hub, &repo, 3, &reloaded, Some(store.ledger())).unwrap();
        drop(store);
        assert!(!facts.has_ci, "{:?}", facts.checks);
        assert!(
            facts.checks.is_empty(),
            "revoked prior context must not appear in checks: {:?}",
            facts.checks
        );
        assert_eq!(
            crate::flow::next(&facts, &reloaded.memory, pass.now).0.step,
            Step::Merge
        );

        // External/non-flow-authored pending status on `OLD` still blocks CI!
        c.hub.put_statuses(
            &super::head(3),
            serde_json::json!([
                {
                    "context": OLD,
                    "state": "pending",
                    "creator": {"login": "external-ci", "id": 999_999, "type": "Bot"}
                }
            ]),
        );
        let store = c.store.borrow();
        let ext_facts =
            read_scope_for_test(&pass, &c.hub, &repo, 3, &reloaded, Some(store.ledger())).unwrap();
        drop(store);
        assert!(ext_facts.has_ci);
        let ext_next = crate::flow::next(&ext_facts, &reloaded.memory, pass.now).0;
        assert_eq!(ext_next.stage, Stage::Ci, "{ext_next:?}");
        assert!(ext_next.description.contains(OLD), "{ext_next:?}");
        assert!(
            ext_facts
                .checks
                .iter()
                .any(|ch| ch.name == OLD && ch.state == crate::flow::Ci::Pending)
        );

        // Unrelated unrecorded context still blocks CI too, while `STEWARD`'s
        // revoked `OLD = pending` remains excluded.
        c.hub.put_statuses(
            &super::head(3),
            serde_json::json!([
                {
                    "context": OLD,
                    "state": "pending",
                    "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
                },
                {
                    "context": "ci/unrelated",
                    "state": "pending",
                    "creator": {"login": "external-ci", "id": 999_999, "type": "Bot"}
                }
            ]),
        );
        let store = c.store.borrow();
        let unrel_facts =
            read_scope_for_test(&pass, &c.hub, &repo, 3, &reloaded, Some(store.ledger())).unwrap();
        drop(store);
        assert!(unrel_facts.has_ci);
        let unrel_next = crate::flow::next(&unrel_facts, &reloaded.memory, pass.now).0;
        assert_eq!(unrel_next.stage, Stage::Ci, "{unrel_next:?}");
        assert!(
            unrel_next.description.contains("ci/unrelated"),
            "{unrel_next:?}"
        );
        assert!(!unrel_next.description.contains(OLD), "{unrel_next:?}");
        assert!(
            unrel_facts
                .checks
                .iter()
                .any(|ch| ch.name == "ci/unrelated" && ch.state == crate::flow::Ci::Pending)
        );
        assert!(!unrel_facts.checks.iter().any(|ch| ch.name == OLD));

        // Restore attested CI and `STEWARD`'s revoked `OLD = pending`; pass settles
        // under `NEW` and lands cleanly.
        c.good_ci(&super::head(3));
        c.hub.put_statuses(
            &super::head(3),
            serde_json::json!([
                {
                    "context": OLD,
                    "state": "pending",
                    "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
                }
            ]),
        );
        let r2 = c.pass(now + 2, false);
        assert_eq!(r2[0].error, None, "{r2:?}");
        assert_eq!(r2[0].next.as_ref().unwrap().step, Step::Merge, "{r2:?}");
        assert_eq!(c.hub.count(Call::Land), 1);
        assert!(
            c.hub
                .statuses(REPO, &super::head(3))
                .unwrap()
                .iter()
                .any(|s| s.context == NEW && s.state == "success")
        );
        assert_eq!(
            c.store.borrow().ledger().by_pr(&repo, 3).unwrap().status(),
            conary_core::ledger::Status::Landed
        );
    }

    // Part B — `require_ci = true` (direct merge) across restart & new-commit
    // isolation: revoking `OLD` to `pending` clears grants, persists `OLD` in
    // `settled_contexts`, never leaks exclusion to `head(4)`, and lets `head(4)`
    // settle under `NEW` and land with flow-revoked `OLD = pending`.
    {
        let mut c = Case::new();
        assert!(c.config.settings.require_ci);
        c.config.settings.settled_context = NEW.into();
        c.hub.flow_review(REPO, 3, crate::flow::Verdict::Running, 1);
        c.hub.put_statuses(
            &super::head(3),
            serde_json::json!([
                {
                    "context": OLD,
                    "state": "success",
                    "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
                }
            ]),
        );
        let repo: conary_core::op::Repo = REPO.parse().unwrap();
        {
            let data = Data::open(c.dir.path(), &repo).unwrap();
            let mut rec = data.load(3).unwrap();
            rec.live.insert(Grant::new(super::head(3), OLD));
            data.save(3, &rec).unwrap();
        }

        let now = crate::flow::jobs::now();
        let r1 = c.pass(now, false);
        assert_eq!(r1[0].error, None, "{r1:?}");
        assert_eq!(r1[0].next.as_ref().unwrap().stage, Stage::Review, "{r1:?}");
        assert!(c.record().live.is_empty());
        assert!(c.record().cleanup.is_empty());
        assert!(
            c.record()
                .settlement_contexts(&super::head(3))
                .contains(OLD)
        );
        assert_eq!(
            c.hub
                .statuses(REPO, &super::head(3))
                .unwrap()
                .iter()
                .find(|s| s.context == OLD)
                .map(|s| s.state.as_str()),
            Some("pending")
        );

        // On a new commit `head(4)`, `head(3)`'s prior context `OLD` is NOT excluded
        // because `OLD` was never written by the flow on `head(4)`.
        c.hub.push(REPO, 3, &super::head(4));
        c.hub.refresh_flow(REPO, 3);
        c.good_ci(&super::head(4));
        c.clean_review_at(2);
        c.hub.put_statuses(
            &super::head(4),
            serde_json::json!([
                {
                    "context": OLD,
                    "state": "pending",
                    "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
                }
            ]),
        );
        let r2 = c.pass(now + 1, false);
        assert_eq!(r2[0].error, None, "{r2:?}");
        assert_eq!(r2[0].next.as_ref().unwrap().stage, Stage::Ci, "{r2:?}");
        assert!(r2[0].next.as_ref().unwrap().description.contains(OLD));
        assert_eq!(c.hub.count(Call::Land), 0);

        // Restoring a head with only flow-revoked `OLD = pending` settles under
        // `NEW` and lands cleanly.
        c.hub.put_statuses(&super::head(4), serde_json::json!([]));
        {
            let data = Data::open(c.dir.path(), &repo).unwrap();
            let mut rec = data.load(3).unwrap();
            c.hub.post_status(
                &super::head(4),
                serde_json::json!({
                    "context": OLD,
                    "state": "pending",
                    "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
                }),
            );
            rec.settled_contexts
                .entry(super::head(4))
                .or_default()
                .insert(OLD.into());
            data.save(3, &rec).unwrap();
        }
        let r3 = c.pass(now + 2, false);
        assert_eq!(r3[0].error, None, "{r3:?}");
        assert_eq!(r3[0].next.as_ref().unwrap().step, Step::Merge, "{r3:?}");
        assert_eq!(c.hub.count(Call::Land), 1);
        assert!(
            c.hub
                .statuses(REPO, &super::head(4))
                .unwrap()
                .iter()
                .any(|s| s.context == NEW && s.state == "success")
        );
    }

    // Part C — Train path (`require_ci = true` and `require_ci = false`):
    // seated under `OLD`, switch to `NEW`, revoke `OLD` to `pending`, stay out
    // of `Stage::Ci`, re-seat under `NEW`, and land cleanly through the train.
    for require_ci in [false, true] {
        let mut c = super::flow_pass_train::train_repo();
        c.config.settings.require_ci = require_ci;
        c.config.settings.settled_context = OLD.into();
        c.hub.put_statuses(&super::head(3), serde_json::json!([]));
        let (_id, _commit) = super::flow_pass_train::seated_and_gating(&c);

        // Switch `settled_context` to `NEW`. Because `seat_granted` checks `NEW`,
        // pass withdraws `(head, OLD)`, revokes `OLD` to `pending`, ignores revoked
        // `OLD = pending` as CI, grants `NEW = success`, and keeps/re-seats the train.
        c.config.settings.settled_context = NEW.into();
        let now = crate::flow::jobs::now();
        let reports = c.pass(now + 5, false);
        assert_eq!(reports[0].error, None, "{reports:?}");
        assert!(c.record().cleanup.is_empty(), "{:?}", c.record().cleanup);
        assert_ne!(
            reports[0].next.as_ref().unwrap().stage,
            Stage::Ci,
            "{reports:?}"
        );

        let statuses = c.hub.statuses(REPO, &super::head(3)).unwrap();
        assert_eq!(
            statuses
                .iter()
                .find(|s| s.context == OLD)
                .map(|s| s.state.as_str()),
            Some("pending")
        );
        assert_eq!(
            statuses
                .iter()
                .find(|s| s.context == NEW)
                .map(|s| s.state.as_str()),
            Some("success")
        );

        let (_id, commit) = super::flow_pass_train::in_flight(&c).unwrap();
        super::flow_pass_train::gate(&c, &commit, "success");
        let landed = c.pass(now + 10, false);
        assert_eq!(landed[0].error, None, "{landed:?}");
        assert_eq!(
            c.store
                .borrow()
                .ledger()
                .by_pr(&REPO.parse().unwrap(), 3)
                .unwrap()
                .status(),
            conary_core::ledger::Status::Landed
        );
    }
}

#[test]
fn a_read_only_custom_settled_pass_skips_status_write_and_writer_lock() {
    const CUSTOM: &str = "ci/custom-settled";
    const ANCHOR: &str = "conary-test/ledger";
    crate::sim::unblocked(120, || {
        let mut c = Case::new();
        c.config.settings.settled_context = CUSTOM.into();
        c.hub.put_statuses(&super::head(3), serde_json::json!([]));
        let ledger = tempfile::tempdir().unwrap();
        let ledger_dir = ledger.path().to_owned();
        anchor::init(&ledger_dir, &log::key_path(&ledger_dir), &c.hub, ANCHOR).unwrap();

        let root = c.dir.path();
        let flow_path = root.join("flow.json");
        let policy_path = root.join("policy.json");
        let secret_path = root.join("secret");
        std::fs::write(&flow_path, serde_json::to_vec(&c.config).unwrap()).unwrap();
        std::fs::write(&policy_path, b"{}").unwrap();
        std::fs::write(&secret_path, b"s").unwrap();
        let runtime = crate::events::Runtime {
            listen: "127.0.0.1:0".parse().unwrap(),
            secret_path,
            repos: vec![REPO.parse().unwrap()],
            data: root.to_path_buf(),
            flow_config: crate::events::FlowConfig::One(flow_path),
            policy: policy_path,
            token_command: "true".into(),
            anchor_repo: Some(ANCHOR.into()),
            worker: "/nonexistent".into(),
            api: "http://127.0.0.1:1".into(),
        };
        let queue = std::sync::Arc::new(crate::events::Queue::open(root).unwrap());
        let kept = conary_core::Kept::new(&ledger_dir);

        // First pass classifies PR 3 and posts `CUSTOM = pending`.
        let first = runtime
            .pass_with_github(
                &c.hub,
                &kept,
                &crate::events::Work { repo: REPO.into() },
                &queue,
            )
            .unwrap();
        assert_eq!(first[0].error, None, "{first:?}");
        let statuses_after_first = c.hub.count(Call::FlowStatus);
        let refs_after_first = c.hub.count(Call::Ref);

        // Second pass is read-only: skips both `FlowStatus` and the ledger writer lock.
        let _held = log::Lock::take(&ledger_dir).unwrap();
        let second = runtime
            .pass_with_github(
                &c.hub,
                &kept,
                &crate::events::Work { repo: REPO.into() },
                &queue,
            )
            .unwrap();
        assert_eq!(second[0].error, None, "{second:?}");
        assert_eq!(c.hub.count(Call::FlowStatus), statuses_after_first);
        assert_eq!(c.hub.count(Call::Ref), refs_after_first);
    });
}
