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
    assert!(!c.record().live.contains(&super::head(3)));
    assert!(!c.record().cleanup.contains(&super::head(3)));

    c.clean_review();
    let reports = c.pass(crate::flow::jobs::now() + 1, false);
    assert_eq!(
        reports[0].next.as_ref().unwrap().step,
        crate::flow::Step::Wait { until: None }
    );
    assert_eq!(c.hub.count(Call::Land), 0);
}
