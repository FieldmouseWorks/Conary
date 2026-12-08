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
    let (kind, err) = execute_for_test(
        &pass,
        &c.hub,
        &facts,
        &mut next,
        &mut record,
        &data,
        Some(&mut *store),
    )
    .unwrap_err();
    assert_eq!(kind, crate::flow::Failure::Status);
    assert!(err.is::<crate::flow::degraded::Changed>(), "{err}");
    assert!(!record.has_live_head(&super::head(3)));
    assert!(!record.has_cleanup_head(&super::head(3)));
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

    // Re-reading fresh facts now sees `OLD` as pending, so `execute_for_test`
    // completes cleanly with no extra status writes.
    let facts =
        read_scope_for_test(&pass, &c.hub, &repo, 3, &record, Some(store.ledger())).unwrap();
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
