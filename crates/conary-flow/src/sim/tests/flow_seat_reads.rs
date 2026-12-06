//! A PR waiting in its train, granted, is read once a pass (Conary#680):
//! its grant stands as long as the decision on a fresh read grants it again
//! the same, so nothing is withdrawn and published again, and the train's
//! own looks again before it steps and before each landing guard what it
//! lands on.
use super::flow_degraded::ops;
use super::flow_pass_case::{Case, REPO};
use super::flow_pass_train::{gate, in_flight, joined, seated_and_gating, train_repo};
use super::head;
use crate::flow::*;
use crate::sim::{Call, On};
use serde_json::json;

/// What one pass of the repository asks GitHub, once the PR's seat is
/// granted and its wait's text has settled.
fn one_pass(c: &super::flow_pass_case::Case, at: u64) -> (usize, Vec<(Call, usize)>) {
    let kinds = [
        Call::Pull,
        Call::FlowSnapshot,
        Call::CheckRuns,
        Call::Statuses,
        Call::Reviews,
        Call::Comments,
        Call::FlowStatus,
        Call::FlowStage,
        Call::FlowOwner,
    ];
    let before = c.hub.calls().len();
    let each: Vec<usize> = kinds.iter().map(|k| c.hub.count(*k)).collect();
    c.pass(at, false);
    let by: Vec<(Call, usize)> = kinds
        .iter()
        .zip(each)
        .map(|(k, n)| (*k, c.hub.count(*k) - n))
        .collect();
    (c.hub.calls().len() - before, by)
}

#[test]
fn a_seated_pr_waiting_in_its_train_is_read_once_a_pass() {
    let c = train_repo();
    seated_and_gating(&c);
    let now = jobs::now();
    // The wait's text settles once its candidate is gating.
    c.pass(now + 1, false);
    let (calls, by) = one_pass(&c, now + 2);
    let writes: usize = by
        .iter()
        .filter(|(k, _)| matches!(k, Call::FlowStatus | Call::FlowStage | Call::FlowOwner))
        .map(|(_, n)| n)
        .sum();
    // At f1480ba three `review-settled` statuses a pass: the grant withdrawn
    // at the pass's start, revoked, and published again.
    let statuses = by.iter().find(|(k, _)| *k == Call::FlowStatus).unwrap().1;
    assert_eq!(statuses, 0, "{by:?}");
    assert_eq!(writes, 0, "{by:?}");
    // At f1480ba: 209 calls, 4 of them writes (the grant withdrawn at the
    // pass's start, revoked and published again, and the stage label).
    assert!(calls <= 105, "{calls} calls: {by:?}");
}

/// The newest settled status on `head`: its state and text.
fn settled(c: &Case, head: &str) -> Option<(String, String)> {
    crate::api::Source::statuses(&c.hub, REPO, head)
        .unwrap()
        .into_iter()
        .find(|s| s.context == SETTLED)
        .map(|s| (s.state, s.description.unwrap_or_default()))
}

/// How many settled statuses were written on `head`.
fn written(c: &Case, head: &str) -> usize {
    c.hub
        .asked(Call::FlowStatus)
        .iter()
        .filter(|a| a.iter().any(|x| x == head))
        .count()
}

/// PR 3 seated and gating, its grant's text settled, and given again
/// unchanged on the pass after.
fn renewed(c: &Case) -> String {
    let (_, commit) = seated_and_gating(c);
    let now = jobs::now();
    c.pass(now + 1, false);
    let before = written(c, &head(3));
    c.pass(now + 2, false);
    assert_eq!(written(c, &head(3)), before, "renewed");
    let (state, _) = settled(c, &head(3)).unwrap();
    assert_eq!(state, "success");
    commit
}

/// A new head takes the full path: the old head's grant is withdrawn, and
/// nothing stands on it.
#[test]
fn a_new_head_withdraws_the_grant_it_held() {
    let c = train_repo();
    renewed(&c);
    c.hub.push(REPO, 3, &head(4));
    c.hub.refresh_flow(REPO, 3);
    c.pass(jobs::now() + 3, false);
    let (state, _) = settled(&c, &head(3)).unwrap();
    assert_ne!(state, "success");
    assert!(c.hub.merged(REPO, 3).is_none());
}

/// Another decision than the seat's wait takes the full path: a hold
/// takes the PR out, its grant withdrawn.
#[test]
fn another_decision_withdraws_the_grant_and_acts() {
    let c = train_repo();
    renewed(&c);
    c.hub.label(REPO, 3, &["hold"]);
    let before = written(&c, &head(3));
    c.pass(jobs::now() + 3, false);
    assert!(written(&c, &head(3)) > before);
    let (state, _) = settled(&c, &head(3)).unwrap();
    assert_ne!(state, "success");
    assert_eq!(ops(&c, "leave").len(), 1);
}

/// The same wait with another text still renews its standing `success` grant
/// without rewriting `review-settled` (Conary#689): the saved decision updates
/// to the new text while GitHub keeps `success` with no extra status write.
#[test]
fn a_wait_whose_text_changed_renews_without_rewriting_status() {
    let c = train_repo();
    let (_, commit) = seated_and_gating(&c);
    super::flow_pass_slots::another(&c, 5);
    c.hub
        .post_status(&head(5), json!({"context": "machine", "state": "success"}));
    let now = jobs::now();
    c.pass(now + 1, false);
    c.pass(now + 2, false);
    assert_eq!(joined(&c), 2);
    let behind = settled(&c, &head(5)).unwrap();
    assert_eq!(behind.0, "success");
    // PR 3 lands: PR 5's wait, now in a candidate of its own, updates its
    // decision text without spending extra status writes on unchanged state.
    gate(&c, &commit, "success");
    c.pass(now + 3, false);
    assert!(c.hub.merged(REPO, 3).is_some());
    let before = written(&c, &head(5));
    let reports = c.pass(now + 4, false);
    let five = reports.iter().find(|r| r.pr == 5).unwrap();
    let said = &five.next.as_ref().unwrap().description;
    assert_ne!(said, &behind.1);
    assert_eq!(written(&c, &head(5)), before, "{five:?}");
    let now_said = settled(&c, &head(5)).unwrap();
    assert_eq!(now_said.0, "success");
    c.pass(now + 5, false);
    assert_eq!(written(&c, &head(5)), before);
}

/// A renewed seat's grant stands only while its decision reads it again: a
/// read that fails withdraws it before the train steps.
#[test]
fn a_renewed_grant_is_withdrawn_when_its_read_fails() {
    let c = train_repo();
    let commit = renewed(&c);
    gate(&c, &commit, "success");
    c.hub.fail(Call::FlowSnapshot.pr(3));
    c.pass(jobs::now() + 3, false);
    let (state, _) = settled(&c, &head(3)).unwrap();
    assert_ne!(state, "success");
    assert!(c.hub.merged(REPO, 3).is_none());
}

/// A hold put on a renewed seat after its decision and before the train
/// steps lands nothing: the step's look again under its lock reads it.
#[test]
fn a_hold_between_a_renewed_decision_and_the_step_lands_nothing() {
    let c = train_repo();
    let commit = renewed(&c);
    gate(&c, &commit, "success");
    // Another PR, decided after the seated one: the hold comes as it's
    // labelled, once PR 3's decision went through.
    super::flow_pass_slots::another(&c, 5);
    c.hub.race(On::from(Call::FlowStage).pr(5), |h| {
        h.label(REPO, 3, &["hold"]);
    });
    let reports = c.pass(jobs::now() + 3, false);
    let three = reports.iter().find(|r| r.pr == 3).unwrap();
    assert!(c.hub.merged(REPO, 3).is_none(), "{three:?}");
    assert!(in_flight(&c).is_some());
    // Read on the next pass, the hold takes it out.
    c.pass(jobs::now() + 4, false);
    assert!(c.hub.merged(REPO, 3).is_none());
    assert_eq!(ops(&c, "leave").len(), 1);
}

/// A renewed seat whose look again before the train's step can't read the
/// PR has its grant withdrawn by that look; the next decision publishes it
/// afresh instead of taking it as standing, and the candidate lands. Found
/// by the single-call sweep: kept as standing, the train found the PR
/// unsettled and took it out, its green candidate broken.
#[test]
fn a_grant_the_steps_look_withdrew_is_published_again() {
    let c = train_repo();
    let commit = renewed(&c);
    gate(&c, &commit, "success");
    // Decided after PR 3, PR 5's stage label comes first; PR 3's next
    // snapshot read is the step's look again, and it fails.
    super::flow_pass_slots::another(&c, 5);
    c.hub.race(On::from(Call::FlowStage).pr(5), |h| {
        h.fail(Call::FlowSnapshot.pr(3));
        h.race(Call::FlowSnapshot.pr(3), |h| {
            h.race(Call::FlowSnapshot.pr(3), |h| h.heal(Call::FlowSnapshot))
        });
    });
    let reports = c.pass(jobs::now() + 3, false);
    let three = reports.iter().find(|r| r.pr == 3).unwrap();
    assert!(
        three
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with("looking again before the train's step")),
        "{three:?}"
    );
    assert!(c.hub.merged(REPO, 3).is_none());
    c.pass(jobs::now() + 4, false);
    assert!(c.hub.merged(REPO, 3).is_some());
    assert_eq!(ops(&c, "leave"), Vec::<serde_json::Value>::new());
}

/// A pass that stops after its start and before a renewed seat's decision,
/// here at the open PRs' read meeting GitHub's limit, leaves the seat's
/// grant standing as it stands between two passes, and steps nothing: the
/// train lands only in a step that looks again under its lock. The next
/// pass decides on it, and the candidate lands. At f1480ba the grant was
/// withdrawn at the pass's start, before the limit.
#[test]
fn a_pass_stopped_before_a_renewed_decision_leaves_the_grant_as_between_passes() {
    let c = train_repo();
    let commit = renewed(&c);
    gate(&c, &commit, "success");
    c.hub.limit(Call::Pulls, Some(60));
    assert!(c.try_pass(jobs::now() + 3).is_err());
    // Read as the next pass would, past the limit this one met.
    c.hub.new_pass();
    assert_eq!(settled(&c, &head(3)).unwrap().0, "success");
    assert!(c.hub.merged(REPO, 3).is_none());
    c.hub.heal(Call::Pulls);
    c.pass(jobs::now() + 4, false);
    assert!(c.hub.merged(REPO, 3).is_some());
    assert_eq!(ops(&c, "leave"), Vec::<serde_json::Value>::new());
}

/// A seat whose grant was held over, decided out of its train (a hold), its
/// revoke refused by GitHub: the decision is still saved and taken, so it
/// leaves, and the PR behind it lands. Withdrawing what's held over before
/// the decision was saved, a refusal there left it seated with an error,
/// and the train wasn't stepped.
#[test]
fn a_held_over_seat_decided_out_leaves_though_its_revoke_is_refused() {
    let c = train_repo();
    renewed(&c);
    let (first, _) = in_flight(&c).unwrap();
    super::flow_pass_slots::another(&c, 5);
    c.hub
        .post_status(&head(5), json!({"context": "machine", "state": "success"}));
    let now = jobs::now();
    c.pass(now + 3, false);
    assert_eq!(joined(&c), 2);
    c.hub.label(REPO, 3, &["hold"]);
    c.hub.refuse_with(
        On::from(Call::FlowStatus).with(&head(3)),
        "Resource not accessible by integration",
    );
    // Decided out, its decision saved and taken in the same pass.
    c.pass(now + 4, false);
    assert_eq!(ops(&c, "leave").len(), 1);
    let saved = c.record().decision.unwrap();
    assert_eq!(saved.step, Step::LeaveTrain, "{saved:?}");
    c.pass(now + 5, false);
    assert!(c.hub.merged(REPO, 3).is_none());
    let (next, commit) = in_flight(&c).expect("PR 5's candidate");
    assert_ne!(next, first);
    gate(&c, &commit, "success");
    c.pass(now + 6, false);
    assert!(c.hub.merged(REPO, 5).is_some());
}

/// A renewed seat whose train label someone took off has it put back on
/// the next pass, and writes no status for it.
#[test]
fn a_seat_whose_train_label_was_taken_off_is_labelled_again() {
    let c = train_repo();
    renewed(&c);
    let train = c
        .config
        .settings
        .stage_labels
        .label(Stage::Train)
        .unwrap()
        .to_owned();
    assert!(labels(&c).contains(&train));
    let off = train.clone();
    c.hub.edit_pull(REPO, 3, move |p| {
        p["labels"]
            .as_array_mut()
            .unwrap()
            .retain(|l| l["name"] != off.as_str());
    });
    assert!(!labels(&c).contains(&train));
    let before = written(&c, &head(3));
    c.pass(jobs::now() + 3, false);
    assert!(labels(&c).contains(&train));
    assert_eq!(written(&c, &head(3)), before);
    assert_eq!(settled(&c, &head(3)).unwrap().0, "success");
}

/// PR 3's labels on GitHub.
fn labels(c: &Case) -> Vec<String> {
    c.hub.pull_json(REPO, 3)["labels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["name"].as_str().unwrap().to_owned())
        .collect()
}
