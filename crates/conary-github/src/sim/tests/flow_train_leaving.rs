//! A PR its decision takes out of the train while it's in an open landing
//! leaves through the step itself, whatever GitHub refuses it of that: it's
//! never merged, a merge GitHub already took of it is settled, and the train
//! goes on for the others (FieldmouseWorks/Conary#684).
use super::flow_degraded::ops;
use super::flow_pass_case::{Case, REPO};
use super::flow_pass_train::{gate, in_flight, joined, state, train_repo};
use super::head;
use crate::api::Source;
use crate::flow::*;
use crate::sim::{Call, Hub, On};
use crate::train::Mark;
use conary_core::ledger::State;
use serde_json::{Value, json};

/// The candidate, and the commit its gate runs on.
type Built = (conary_core::CandidateId, String);

/// PRs 3 and 5 in one candidate, green, 3 landed and 5's landing open: its
/// head says it's landing, and `merge` armed what GitHub does with its
/// merge. PR 7 is seated behind. The pass after this one runs at
/// `jobs::now() + 6` or later.
pub(super) fn open_landing(c: &Case, merge: impl FnOnce(&Hub)) -> Built {
    super::flow_pass_slots::another(c, 5);
    c.hub
        .post_status(&head(5), json!({"context": "machine", "state": "success"}));
    let now = jobs::now();
    let reports = c.pass(now, false);
    let built = in_flight(c).unwrap_or_else(|| panic!("no candidate: {reports:?}"));
    assert_eq!(joined(c), 2, "{reports:?}");
    super::flow_pass_slots::another(c, 7);
    c.hub
        .post_status(&head(7), json!({"context": "machine", "state": "success"}));
    c.pass(now + 1, false);
    assert_eq!(joined(c), 3);
    gate(c, &built.1, "success");
    // 3 lands, and once GitHub shows it, 5's head is marked landing and its
    // merge goes as `merge` says.
    merge(&c.hub);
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
    assert_eq!(state(c, built.0), State::Green);
    built
}

/// 5's merge fails once: its landing is open, nothing merged.
pub(super) fn failed_merge(h: &Hub) {
    h.fail(On::from(Call::Land).pr(5));
}

/// Its decision takes 5 out: a hold is put on it.
pub(super) fn hold_5(h: &Hub) {
    h.label(REPO, 5, &["hold"]);
}

/// Every write of the steward's `review-settled` status on 5's head GitHub
/// refuses, for good.
pub(super) fn refuse_revoke(h: &Hub) {
    h.refuse_with(
        On::from(Call::FlowStatus).with(&head(5)),
        "Resource not accessible by integration",
    );
}

/// The latest `review-settled` state on `sha`, as GitHub shows it.
fn settled_on(c: &Case, sha: &str) -> Option<String> {
    c.hub
        .statuses(REPO, sha)
        .unwrap()
        .into_iter()
        .find(|s| s.context == "review-settled")
        .map(|s| s.state)
}

/// How many times GitHub was asked to merge PR `pr`.
pub(super) fn merges_asked(c: &Case, pr: u64) -> usize {
    c.hub
        .asked(Call::Land)
        .iter()
        .filter(|a| a.iter().any(|x| *x == pr.to_string()))
        .count()
}

/// The ledger's ops of `kind` for PR `pr`'s change.
pub(super) fn op_of(c: &Case, kind: &str, pr: u64) -> Vec<Value> {
    let change = c
        .store
        .borrow()
        .ledger()
        .changes()
        .find(|ch| ch.pr == pr)
        .map(|ch| json!(ch.id))
        .expect("a change");
    ops(c, kind)
        .into_iter()
        .filter(|op| {
            let body = op.pointer("/op/body").or(op.pointer("/body")).unwrap();
            body["change"] == change
        })
        .collect()
}

/// The candidates the train has built, each with the PRs it holds.
pub(super) fn candidates(c: &Case) -> Vec<Vec<u64>> {
    let store = c.store.borrow();
    let ledger = store.ledger();
    let repo: conary_core::op::Repo = REPO.parse().unwrap();
    ledger
        .train(&repo)
        .map(|t| {
            t.candidates()
                .iter()
                .map(|id| {
                    ledger
                        .candidate(*id)
                        .unwrap()
                        .changes
                        .iter()
                        .map(|m| ledger.change(m.change).unwrap().pr)
                        .collect()
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 7, behind, is in a candidate of its own; its gate passes, and it lands.
pub(super) fn seven_lands(
    c: &Case,
    first: conary_core::CandidateId,
    now: u64,
) -> Result<(), String> {
    let Some((_, commit)) = in_flight(c).filter(|(id, _)| *id != first) else {
        return Err(format!("no candidate for 7: {:?}", candidates(c)));
    };
    gate(c, &commit, "success");
    let reports = c.pass(now, false);
    if c.hub.merged(REPO, 7).is_none() {
        return Err(format!("7 didn't land: {reports:?}"));
    }
    Ok(())
}

/// GitHub refuses PR 5's revoking status for good, while 5 is in its open
/// landing and its decision takes it out: 5 is never merged, it leaves
/// through the step, and PR 7 behind it lands in the next candidate. At
/// 5e85721 the step was skipped while 5's decision failed, for good: its
/// candidate stayed green, waiting on 5, and nothing behind it moved.
#[test]
fn a_pr_decided_out_of_an_open_landing_leaves_though_its_revoke_is_refused() {
    let c = train_repo();
    let (id, _) = open_landing(&c, failed_merge);
    hold_5(&c.hub);
    refuse_revoke(&c.hub);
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
    assert_eq!(op_of(&c, "leave", 5).len(), 1, "5 didn't leave");
    seven_lands(&c, id, now + 4).unwrap();
    assert!(c.hub.merged(REPO, 5).is_none());
    assert_eq!(merges_asked(&c, 5), 1, "only the merge that failed");
}

/// Once GitHub takes the steward's status again, the revoke it refused is
/// paid: 5's head stops saying it's settled.
#[test]
fn the_refused_revoke_is_paid_once_github_takes_it() {
    let c = train_repo();
    open_landing(&c, failed_merge);
    hold_5(&c.hub);
    refuse_revoke(&c.hub);
    let now = jobs::now() + 6;
    c.pass(now, false);
    assert_eq!(settled_on(&c, &head(5)).as_deref(), Some("success"));
    c.hub.heal(Call::FlowStatus);
    // Its retry comes due, and the pass after.
    for t in [200, 400] {
        c.pass(now + t, false);
    }
    assert_ne!(settled_on(&c, &head(5)).as_deref(), Some("success"));
    assert!(c.hub.merged(REPO, 5).is_none());
}

/// Every status write on 5's head refused, the train's own mark too: the
/// step can't take 5 out either, so the train waits on it. What it never
/// does is merge it.
#[test]
fn with_every_status_on_its_head_refused_a_pr_decided_out_is_never_merged() {
    let c = train_repo();
    open_landing(&c, failed_merge);
    hold_5(&c.hub);
    refuse_revoke(&c.hub);
    c.hub.refuse_with(
        On::from(Call::Mark).with(&head(5)),
        "Resource not accessible by integration",
    );
    let now = jobs::now() + 6;
    for t in [0, 1, 200, 400, 1000] {
        let reports = c.pass(now + t, false);
        assert!(c.hub.merged(REPO, 5).is_none(), "5 merged: {reports:?}");
    }
    assert_eq!(merges_asked(&c, 5), 1, "only the merge that failed");
}

/// The flow's reads of PR 5 answer from GitHub as it is now: the open
/// list, the PR, and its snapshot.
fn stale_pr(h: &Hub) {
    h.stale(Call::Pulls);
    h.stale(Call::Pull.pr(5));
    h.stale(Call::FlowSnapshot.pr(5));
}

/// GitHub took 5's merge and its answer was lost, and the flow's reads of
/// the PR lag behind ([`stale_pr`]), so its decision, on a hold, takes it
/// out. Trunk reads as it is: the step finds the merge on trunk, waits for
/// GitHub to show it, and records it as 5's landing, never merging it again
/// nor taking it out.
#[test]
fn a_merge_github_took_is_settled_though_the_pr_was_decided_out() {
    let c = train_repo();
    let (id, _) = open_landing(&c, |h| {
        h.lose(On::from(Call::Land).pr(5));
        h.race(On::from(Call::Land).pr(5), |h| {
            hold_5(h);
            stale_pr(h);
        });
    });
    assert!(c.hub.merged(REPO, 5).is_some(), "the merge wasn't taken");
    let now = jobs::now() + 6;
    let reports = c.pass(now, false);
    let five = reports.iter().find(|r| r.pr == 5).expect("5 read open");
    assert_eq!(five.next.as_ref().unwrap().step, Step::LeaveTrain);
    assert!(op_of(&c, "leave", 5).is_empty(), "5 taken out: {reports:?}");
    for call in [Call::Pulls, Call::Pull, Call::FlowSnapshot] {
        c.hub.fresh(call);
    }
    for t in [1, 2] {
        c.pass(now + t, false);
    }
    assert_eq!(merges_asked(&c, 5), 1, "merged again");
    assert_eq!(op_of(&c, "land", 5).len(), 1, "5's landing not recorded");
    assert!(op_of(&c, "leave", 5).is_empty());
    assert!(ops(&c, "outside").is_empty());
    assert!(
        matches!(state(&c, id), State::Finished { .. }),
        "{:?}",
        state(&c, id)
    );
    seven_lands(&c, id, now + 4).unwrap();
}

/// As above, but trunk lags too (its tip, and what links its commits to
/// PRs), so neither check for a merge GitHub took finds it: 5 leaves, as
/// one the steward no longer says is settled does. No pass reads it again,
/// and the ledger writer's next sync records its merge as its landing, by
/// a status on its head: not lost, and no outside op.
#[test]
fn a_merge_invisible_to_both_checks_is_recorded_once_github_shows_it() {
    let c = train_repo();
    open_landing(&c, |h| {
        h.lose(On::from(Call::Land).pr(5));
        h.race(On::from(Call::Land).pr(5), |h| {
            hold_5(h);
            stale_pr(h);
            h.stale(Call::Branch);
            h.stale(Call::CommitPulls);
            h.stale(Call::Commit);
        });
    });
    let now = jobs::now() + 6;
    let reports = c.pass(now, false);
    assert_eq!(
        op_of(&c, "leave", 5).len(),
        1,
        "5 not taken out: {reports:?}"
    );
    for call in [
        Call::Pulls,
        Call::Pull,
        Call::FlowSnapshot,
        Call::Branch,
        Call::CommitPulls,
        Call::Commit,
    ] {
        c.hub.fresh(call);
    }
    for t in [1, 2, 3] {
        c.pass(now + t, false);
    }
    assert_eq!(merges_asked(&c, 5), 1, "merged again");
    // No pass reads 5 again: it's closed, and out of the train. The ledger
    // writer's sync, as `cn sync` runs one, reads trunk and records it.
    {
        let mut store = c.store.borrow_mut();
        let dir = store.dir().to_owned();
        let config = crate::flow::ledger::config(&c.config.settings);
        let repo: conary_core::op::Repo = REPO.parse().unwrap();
        let gathered = crate::ingest::gather(
            &c.hub,
            &config,
            &repo,
            Some(&crate::cache::Cache::beside(&dir)),
        )
        .unwrap();
        crate::ingest::sync(&mut store, &c.hub, gathered).unwrap();
    }
    assert_eq!(
        op_of(&c, "land", 5).len(),
        1,
        "5's merge was never recorded"
    );
    assert!(ops(&c, "outside").is_empty());
}

/// A PR closed while seated in an open landing leaves as it did before,
/// and the PR behind it lands.
#[test]
fn a_pr_closed_in_an_open_landing_leaves_and_the_next_lands() {
    let c = train_repo();
    let (id, _) = open_landing(&c, failed_merge);
    c.hub.close(REPO, 5);
    let now = jobs::now() + 6;
    for t in 0..3 {
        c.pass(now + t, false);
    }
    assert!(c.hub.merged(REPO, 5).is_none());
    seven_lands(&c, id, now + 4).unwrap();
    assert!(c.hub.merged(REPO, 5).is_none());
}

/// A PR decided out whose effect failed after its revoke was taken, at its
/// stage label, is still joined, in no landing: the step takes it out
/// before anything is built, so no candidate holds it and no gate runs for
/// it, and PR 3 ahead lands. At 5e85721 the step was skipped while 5's
/// stage label was refused, and 3 never landed.
#[test]
fn a_pr_decided_out_but_still_joined_costs_no_one_a_gate() {
    let c = train_repo();
    let (_, commit) = super::flow_pass_train::seated_and_gating(&c);
    super::flow_pass_slots::another(&c, 5);
    c.hub
        .post_status(&head(5), json!({"context": "machine", "state": "success"}));
    let now = jobs::now();
    c.pass(now + 1, false);
    assert_eq!(joined(&c), 2);
    hold_5(&c.hub);
    c.hub.refuse_with(
        Call::FlowStage.pr(5),
        "Resource not accessible by integration",
    );
    gate(&c, &commit, "success");
    for t in [2, 3] {
        c.pass(now + t, false);
    }
    assert!(c.hub.merged(REPO, 3).is_some(), "3 didn't land");
    assert!(c.hub.merged(REPO, 5).is_none());
    assert_eq!(op_of(&c, "leave", 5).len(), 1, "5 didn't leave");
    assert!(
        candidates(&c).iter().all(|prs| !prs.contains(&5)),
        "a candidate held 5: {:?}",
        candidates(&c)
    );
}
