//! A PR its decision takes out of the train while it's in an open landing
//! leaves through the step itself, whatever GitHub refuses it of that: it's
//! never merged, a merge GitHub already took of it is settled, and the train
//! goes on for the others (FieldmouseWorks/Conary#684).
use super::flow_degraded::ops;
use super::flow_pass_case::{Case, REPO};
use super::flow_pass_train::{gate, in_flight, joined, state, train_repo};
use super::head;
use crate::flow::*;
use crate::sim::{Call, On};
use crate::train::Mark;
use conary_core::ledger::State;
use serde_json::json;

/// PRs 3 and 5 in one candidate, green, 3 landed and 5's landing open:
/// its head says it's landing, and GitHub's merge of it failed once. PR 7
/// is seated behind. The candidate, and its commit.
fn open_landing(c: &Case) -> (conary_core::CandidateId, String) {
    super::flow_pass_slots::another(c, 5);
    c.hub
        .post_status(&head(5), json!({"context": "machine", "state": "success"}));
    let now = jobs::now();
    let reports = c.pass(now, false);
    let (id, commit) = in_flight(c).unwrap_or_else(|| panic!("no candidate: {reports:?}"));
    assert_eq!(joined(c), 2, "{reports:?}");
    super::flow_pass_slots::another(c, 7);
    c.hub
        .post_status(&head(7), json!({"context": "machine", "state": "success"}));
    c.pass(now + 1, false);
    assert_eq!(joined(c), 3);
    gate(c, &commit, "success");
    // 3 lands, and once GitHub shows it, 5's head is marked landing and its
    // merge fails.
    c.hub.fail(On::from(Call::Land).pr(5));
    let mut reports = Vec::new();
    for t in 2..6 {
        if c.hub.marked().contains(&(head(5), Mark::Landing)) {
            break;
        }
        reports = c.pass(now + t, false);
    }
    c.hub.heal(Call::Land);
    assert!(
        c.hub.marked().contains(&(head(5), Mark::Landing)),
        "5's landing never opened: {reports:?}"
    );
    assert!(c.hub.merged(REPO, 3).is_some(), "{reports:?}");
    assert!(c.hub.merged(REPO, 5).is_none(), "{reports:?}");
    assert_eq!(state(c, id), State::Green);
    (id, commit)
}

/// GitHub refuses PR 5's revoking status for good, while 5 is in its open
/// landing and its decision takes it out (a hold put on it): 5 is never
/// merged, it leaves, and PR 7 behind it lands in the next candidate.
#[test]
fn a_pr_decided_out_of_an_open_landing_leaves_though_its_revoke_is_refused() {
    let c = train_repo();
    let (id, _) = open_landing(&c);
    c.hub.label(REPO, 5, &["hold"]);
    c.hub.refuse_with(
        On::from(Call::FlowStatus).with(&head(5)),
        "Resource not accessible by integration",
    );
    let now = jobs::now() + 6;
    for t in 0..3 {
        let reports = c.pass(now + t, false);
        assert!(c.hub.merged(REPO, 5).is_none(), "5 merged: {reports:?}");
    }
    assert!(
        !matches!(state(&c, id), State::Green | State::Gating),
        "its candidate still waits on 5: {:?}",
        state(&c, id)
    );
    assert_eq!(ops(&c, "leave").len(), 1, "5 didn't leave, or not alone");
    let (next, commit) = in_flight(&c).expect("a candidate for 7");
    assert_ne!(next, id);
    gate(&c, &commit, "success");
    let reports = c.pass(now + 4, false);
    assert!(
        c.hub.merged(REPO, 7).is_some(),
        "7 didn't land: {reports:?}"
    );
    assert!(c.hub.merged(REPO, 5).is_none());
}
