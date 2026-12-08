//! An unchanged commit status state is not written again, and a head that
//! reaches GitHub's permanent 1,000-status cap (HTTP 422) stops retrying
//! status writes and gets one comment explaining it needs a new commit
//! (Conary#689).

use super::flow_pass_case::{Case, REPO};
use super::flow_pass_train::{gate, joined, seated_and_gating, train_repo};
use super::head;
use crate::api::Source;
use crate::flow::*;
use crate::sim::{Call, On, STEWARD};
use crate::train::{CONTEXT, Forge, Mark};
use serde_json::json;

const CAP_MESSAGE: &str = r#"Validation Failed [{"resource":"Status","code":"custom","message":"This SHA and context has reached the maximum number of statuses."}]"#;

fn flow_status_writes(c: &Case, sha: &str) -> usize {
    c.hub
        .asked(Call::FlowStatus)
        .iter()
        .filter(|a| a.iter().any(|x| x == sha))
        .count()
}

fn train_mark_writes(c: &Case, sha: &str) -> usize {
    c.hub
        .asked(Call::Mark)
        .iter()
        .filter(|a| a.iter().any(|x| x == sha))
        .count()
}

fn latest_settled(c: &Case, sha: &str) -> Option<(String, Option<String>)> {
    c.hub
        .statuses(REPO, sha)
        .unwrap()
        .into_iter()
        .find(|s| s.context == SETTLED)
        .map(|s| (s.state, s.creator.map(|u| u.login)))
}

fn cap_comments(c: &Case, pr: u64) -> Vec<String> {
    c.hub
        .comments(REPO, pr)
        .unwrap()
        .into_iter()
        .filter_map(|c| c.body)
        .filter(|b| b.contains("1,000-status cap"))
        .collect()
}

/// A PR on hold through ten passes with nothing changed writes one
/// `review-settled` status, not ten.
#[test]
fn a_held_pr_through_ten_passes_writes_one_status() {
    let c = Case::new();
    c.hub.label(REPO, 3, &["hold"]);
    let now = jobs::now();
    for i in 0..10 {
        let reports = c.pass(now + i, false);
        assert_eq!(reports[0].error, None, "pass {i}: {reports:?}");
    }
    assert_eq!(flow_status_writes(&c, &head(3)), 1);
    assert_eq!(
        latest_settled(&c, &head(3)),
        Some(("pending".into(), Some(STEWARD.into())))
    );
}

/// Alternating pending descriptions/texts with unchanged `pending` state must
/// never write another `review-settled` status.
#[test]
fn alternating_pending_descriptions_write_no_extra_status() {
    let c = Case::new();
    let now = jobs::now();
    let mut descriptions = std::collections::BTreeSet::new();
    for i in 0..10 {
        // Alternate between held (excluded, "On hold (the hold label)") and
        // draft ("Draft PR; waiting until ready for review"): two distinct
        // pending texts with the same `pending` state.
        if i % 2 == 0 {
            c.hub.label(REPO, 3, &["hold"]);
            c.hub.edit_flow(REPO, 3, |s| s.draft = false);
        } else {
            c.hub.label(REPO, 3, &[]);
            c.hub.edit_flow(REPO, 3, |s| s.draft = true);
        }
        let reports = c.pass(now + i, false);
        assert_eq!(reports[0].error, None, "pass {i}: {reports:?}");
        descriptions.insert(reports[0].next.as_ref().unwrap().description.clone());
    }
    assert!(
        descriptions.len() >= 2,
        "test must exercise distinct pending texts: {descriptions:?}"
    );
    assert_eq!(flow_status_writes(&c, &head(3)), 1);
}

/// A PR seated and gating through ten passes with nothing changed writes no
/// `review-settled` or `conary/train` status after the first seated pass.
#[test]
fn a_seated_and_gating_pr_through_ten_passes_writes_none_after_the_first() {
    let c = train_repo();
    seated_and_gating(&c);
    let now = jobs::now();
    // First pass while seated settles the seated wait decision.
    c.pass(now + 1, false);
    let settled_before = flow_status_writes(&c, &head(3));
    let train_before = train_mark_writes(&c, &head(3));
    for i in 2..12 {
        let reports = c.pass(now + i, false);
        assert_eq!(reports[0].error, None, "pass {i}: {reports:?}");
    }
    assert_eq!(flow_status_writes(&c, &head(3)), settled_before);
    assert_eq!(train_mark_writes(&c, &head(3)), train_before);
    assert_eq!(
        latest_settled(&c, &head(3)),
        Some(("success".into(), Some(STEWARD.into())))
    );
}

/// A decision changing back and forth between `pending` and `success` is
/// written each time its state changes.
#[test]
fn a_decision_changing_back_and_forth_is_written_each_time() {
    let c = train_repo();
    let now = jobs::now();

    // Pending (held) -> writes pending.
    c.hub.label(REPO, 3, &["hold"]);
    c.pass(now, false);
    assert_eq!(
        latest_settled(&c, &head(3)),
        Some(("pending".into(), Some(STEWARD.into())))
    );
    let after_hold_1 = flow_status_writes(&c, &head(3));
    assert_eq!(after_hold_1, 1);

    // Released -> joins train (success), written.
    c.hub.label(REPO, 3, &[]);
    c.pass(now + 1, false);
    assert_eq!(
        latest_settled(&c, &head(3)),
        Some(("success".into(), Some(STEWARD.into())))
    );
    let after_join_1 = flow_status_writes(&c, &head(3));
    assert!(after_join_1 > after_hold_1);

    // Held again -> leaves train (pending), written.
    c.hub.label(REPO, 3, &["hold"]);
    c.pass(now + 2, false);
    assert_eq!(
        latest_settled(&c, &head(3)),
        Some(("pending".into(), Some(STEWARD.into())))
    );
    let after_hold_2 = flow_status_writes(&c, &head(3));
    assert!(after_hold_2 > after_join_1);

    // Released again -> joins train again (success), written.
    c.hub.label(REPO, 3, &[]);
    c.pass(now + 3, false);
    assert_eq!(
        latest_settled(&c, &head(3)),
        Some(("success".into(), Some(STEWARD.into())))
    );
    let after_join_2 = flow_status_writes(&c, &head(3));
    assert!(after_join_2 > after_hold_2);

    // Held a third time -> pending again, written.
    c.hub.label(REPO, 3, &["hold"]);
    c.pass(now + 4, false);
    assert_eq!(
        latest_settled(&c, &head(3)),
        Some(("pending".into(), Some(STEWARD.into())))
    );
    assert!(flow_status_writes(&c, &head(3)) > after_join_2);

    // Meanwhile `conary/train` stayed pending through join/leave/join/leave,
    // so it was only written once on the very first join.
    assert_eq!(train_mark_writes(&c, &head(3)), 1);
}

/// A status written by another account under `review-settled` or `conary/train`
/// never counts as the flow's own.
#[test]
fn another_accounts_status_never_counts_as_the_flows_own() {
    // 1. Another account posts `review-settled = pending`: flow still writes its own.
    let c = Case::new();
    c.hub.label(REPO, 3, &["hold"]);
    c.hub.post_status(
        &head(3),
        json!({
            "context": SETTLED,
            "state": "pending",
            "description": "spoofed pending",
            "creator": {"login": "outsider", "id": crate::sim::id("outsider"), "type": "User"}
        }),
    );
    let now = jobs::now();
    c.pass(now, false);
    assert_eq!(flow_status_writes(&c, &head(3)), 1);
    assert_eq!(
        latest_settled(&c, &head(3)),
        Some(("pending".into(), Some(STEWARD.into())))
    );

    // 2. Another account posts a newer `review-settled = success` on top of the
    // flow's `pending`: flow writes `pending` again to cover it.
    c.hub.post_status(
        &head(3),
        json!({
            "context": SETTLED,
            "state": "success",
            "description": "spoofed success",
            "creator": {"login": "outsider", "id": crate::sim::id("outsider"), "type": "User"}
        }),
    );
    c.pass(now + 1, false);
    assert_eq!(flow_status_writes(&c, &head(3)), 2);
    assert_eq!(
        latest_settled(&c, &head(3)),
        Some(("pending".into(), Some(STEWARD.into())))
    );

    // 3. Another account posts `conary/train = pending`: train still writes its own.
    let tc = train_repo();
    tc.hub.post_status(
        &head(3),
        json!({
            "context": CONTEXT,
            "state": "pending",
            "description": "outsider train pending",
            "creator": {"login": "outsider", "id": crate::sim::id("outsider"), "type": "User"}
        }),
    );
    seated_and_gating(&tc);
    assert_eq!(train_mark_writes(&tc, &head(3)), 1);

    // 4. Another account overwrites `review-settled` on a seated PR: `renews`
    // does not trust stale local memory and republishes `success`.
    tc.pass(now + 1, false);
    let before = flow_status_writes(&tc, &head(3));
    tc.hub.post_status(
        &head(3),
        json!({
            "context": SETTLED,
            "state": "success",
            "description": "outsider success",
            "creator": {"login": "outsider", "id": crate::sim::id("outsider"), "type": "User"}
        }),
    );
    tc.pass(now + 2, false);
    assert!(flow_status_writes(&tc, &head(3)) > before);
    assert_eq!(
        latest_settled(&tc, &head(3)),
        Some(("success".into(), Some(STEWARD.into())))
    );
}

/// Landing still reads `review-settled` from GitHub rather than trusting what
/// the flow remembers writing.
#[test]
fn landing_still_reads_settled_status_from_github() {
    let c = train_repo();
    let (_, commit) = seated_and_gating(&c);
    let now = jobs::now();
    c.pass(now + 1, false);
    gate(&c, &commit, "success");
    // Strip the flow's settled status on GitHub after the decision renewed
    // its standing grant and right as the train step starts, so GitHub no
    // longer shows `review-settled = success` when landing checks GitHub.
    c.hub.race(On::from(Call::DefaultBranch), |h| {
        let mut statuses = h.statuses_json(&head(3));
        statuses
            .as_array_mut()
            .unwrap()
            .retain(|s| s["context"] != SETTLED);
        h.put_statuses(&head(3), statuses);
    });
    c.pass(now + 2, false);
    assert!(c.hub.merged(REPO, 3).is_none());
}

/// A 422 status-cap response stops retrying status writes on subsequent passes
/// and posts one comment per capped head, with no new label or second context.
/// Pushing a new commit resumes normal status writes.
#[test]
fn status_cap_422_stops_retrying_and_posts_one_comment_per_capped_head() {
    let c = Case::new();
    c.clean_review();
    c.hub.label(REPO, 3, &["hold"]);
    c.hub
        .refuse_status(On::from(Call::FlowStatus).with(&head(3)), 422, CAP_MESSAGE);
    let now = jobs::now();

    // Pass 1 hits the 422 cap once, posts one comment, and does not enter error/retry.
    let r1 = c.pass(now, false);
    assert_eq!(r1[0].error, None, "{r1:?}");
    assert_eq!(flow_status_writes(&c, &head(3)), 1);
    assert_eq!(cap_comments(&c, 3).len(), 1);
    assert!(cap_comments(&c, 3)[0].contains("new commit"));

    // Subsequent passes on the same head do not retry the status write and do
    // not post additional comments.
    for i in 1..6 {
        let r = c.pass(now + i, false);
        assert_eq!(r[0].error, None, "pass {i}: {r:?}");
    }
    assert_eq!(flow_status_writes(&c, &head(3)), 1);
    assert_eq!(cap_comments(&c, 3).len(), 1);

    // Removing the hold on the same capped head must not merge or retry status.
    c.hub.label(REPO, 3, &[]);
    let released = c.pass(now + 10, false);
    assert_eq!(released[0].error, None, "{released:?}");
    assert!(c.hub.merged(REPO, 3).is_none());
    assert_eq!(
        released[0].next.as_ref().unwrap().step,
        Step::Wait { until: None }
    );
    assert!(
        released[0]
            .next
            .as_ref()
            .unwrap()
            .description
            .contains("1,000-status cap")
    );
    assert_eq!(flow_status_writes(&c, &head(3)), 1);
    assert_eq!(cap_comments(&c, 3).len(), 1);

    // No second status context and no new label were invented.
    let contexts: Vec<String> = c
        .hub
        .statuses(REPO, &head(3))
        .unwrap()
        .into_iter()
        .map(|s| s.context)
        .collect();
    assert!(
        contexts
            .iter()
            .all(|ctx| ctx == SETTLED || !ctx.contains("settled")),
        "{contexts:?}"
    );
    assert!(
        c.hub.pull(REPO, 3).unwrap().labels.is_empty(),
        "no new label should be added for a capped head"
    );

    // Pushing a new commit starts fresh and writes `review-settled` normally.
    c.hub.push(REPO, 3, &head(4));
    c.hub.refresh_flow(REPO, 3);
    c.hub.label(REPO, 3, &["hold"]);
    let r_new = c.pass(now + 20, false);
    assert_eq!(r_new[0].error, None, "{r_new:?}");
    assert_eq!(flow_status_writes(&c, &head(4)), 1);
    assert_eq!(
        latest_settled(&c, &head(4)),
        Some(("pending".into(), Some(STEWARD.into())))
    );
    assert_eq!(cap_comments(&c, 3).len(), 1);
}

/// When a PR ready to land hits the 422 status cap while granting
/// `review-settled = success`, it does not merge, posts one comment, and does
/// not retry on subsequent passes.
#[test]
fn status_cap_422_on_grant_blocks_landing_without_retrying() {
    let c = Case::new();
    c.clean_review();
    // Seed an existing `pending` status so `act` skips revoke and hits 422 on grant.
    c.hub.post_status(
        &head(3),
        json!({
            "context": SETTLED,
            "state": "pending",
            "description": "waiting",
            "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
        }),
    );
    c.hub
        .refuse_status(On::from(Call::FlowStatus).with(&head(3)), 422, CAP_MESSAGE);
    let now = jobs::now();
    for i in 0..5 {
        let r = c.pass(now + i, false);
        assert_eq!(r[0].error, None, "pass {i}: {r:?}");
        assert!(c.hub.merged(REPO, 3).is_none());
        assert_eq!(r[0].next.as_ref().unwrap().step, Step::Wait { until: None });
    }
    assert_eq!(flow_status_writes(&c, &head(3)), 1);
    assert_eq!(cap_comments(&c, 3).len(), 1);
}

/// If posting the cap comment fails transiently, the next pass retries the
/// comment once without retrying the permanently capped status write.
#[test]
fn status_cap_retries_comment_without_retrying_status_write() {
    let c = Case::new();
    c.hub.label(REPO, 3, &["hold"]);
    c.hub
        .refuse_status(On::from(Call::FlowStatus).with(&head(3)), 422, CAP_MESSAGE);
    c.hub.fail(Call::FlowComment);
    let now = jobs::now();

    let r1 = c.pass(now, false);
    assert!(r1[0].error.is_some(), "{r1:?}");
    assert_eq!(flow_status_writes(&c, &head(3)), 1);
    assert_eq!(cap_comments(&c, 3).len(), 0);

    c.hub.heal(Call::FlowComment);
    let r2 = c.pass(now + 100, false);
    assert_eq!(r2[0].error, None, "{r2:?}");
    // Still only 1 status write attempt total; comment now posted once.
    assert_eq!(flow_status_writes(&c, &head(3)), 1);
    assert_eq!(cap_comments(&c, 3).len(), 1);

    let r3 = c.pass(now + 200, false);
    assert_eq!(r3[0].error, None, "{r3:?}");
    assert_eq!(flow_status_writes(&c, &head(3)), 1);
    assert_eq!(cap_comments(&c, 3).len(), 1);
}

/// A seated PR whose `conary/train` status is not `pending` and hits HTTP 422
/// status-cap still leaves the train cleanly (never trapping the PR or
/// stalling the train), records the cap, posts one comment, and does not
/// retry or re-join on that capped head.
#[test]
fn seated_pr_leaves_train_cleanly_when_train_status_is_422_capped() {
    let c = train_repo();
    seated_and_gating(&c);
    let now = jobs::now();
    c.pass(now + 1, false);
    assert_eq!(joined(&c), 1);

    // Put another account's `conary/train = pending` status on head(3) so
    // `train::leave` must attempt `forge.mark(Mark::Waiting)` (another account
    // never counts as the flow's own), then refuse that write with 422 cap.
    c.hub.post_status(
        &head(3),
        json!({
            "context": CONTEXT,
            "state": "pending",
            "description": "outsider train status",
            "creator": {"login": "outsider", "id": crate::sim::id("outsider"), "type": "User"}
        }),
    );
    let marks_before = train_mark_writes(&c, &head(3));
    c.hub
        .refuse_status(On::from(Call::Mark).with(&head(3)), 422, CAP_MESSAGE);
    c.hub.label(REPO, 3, &["hold"]);

    let r1 = c.pass(now + 2, false);
    assert_eq!(r1[0].error, None, "{r1:?}");
    assert_eq!(r1[0].next.as_ref().unwrap().step, Step::LeaveTrain);
    assert_eq!(joined(&c), 0, "422-capped PR must still vacate the train");
    assert_eq!(train_mark_writes(&c, &head(3)), marks_before + 1);
    assert!(c.record().is_capped(&head(3), CONTEXT));
    assert_eq!(cap_comments(&c, 3).len(), 1);
    assert!(cap_comments(&c, 3)[0].contains(CONTEXT));

    // Releasing the hold on the same capped head must not re-join or retry `Call::Mark`.
    c.hub.label(REPO, 3, &[]);
    let r2 = c.pass(now + 3, false);
    assert_eq!(r2[0].error, None, "{r2:?}");
    assert_eq!(joined(&c), 0);
    assert_eq!(
        r2[0].next.as_ref().unwrap().step,
        Step::Wait { until: None }
    );
    assert_eq!(train_mark_writes(&c, &head(3)), marks_before + 1);
    assert_eq!(cap_comments(&c, 3).len(), 1);
}

/// `Mark::Landing` is never skipped on a state-only `"success"` match: even if
/// `conary/train` already carries `"success"` with a different description,
/// `land_next` writes `Mark::Landing` with the active candidate's description
/// so `landing_marked` crash recovery matches it.
#[test]
fn landing_mark_is_always_written_with_the_candidates_description() {
    let c = train_repo();
    let (id, commit) = seated_and_gating(&c);
    let now = jobs::now();
    c.pass(now + 1, false);
    // Simulate a stale `"success"` train status with a different description.
    c.hub
        .mark(
            REPO,
            &head(3),
            Mark::Landing,
            "landing with candidate stale",
            None,
        )
        .unwrap();
    let marks_before = train_mark_writes(&c, &head(3));
    gate(&c, &commit, "success");
    // Pause right before `land` fails so we can inspect the written `Mark::Landing`
    // description before `retired` flips it back to pending.
    c.hub.fail(Call::Land);
    c.pass(now + 2, false);
    assert_eq!(train_mark_writes(&c, &head(3)), marks_before + 1);
    let latest_train = c
        .hub
        .statuses(REPO, &head(3))
        .unwrap()
        .into_iter()
        .find(|s| s.context == CONTEXT)
        .unwrap();
    assert_eq!(latest_train.state, "success");
    assert_eq!(
        latest_train.description.as_deref(),
        Some(format!("landing with candidate {id}").as_str())
    );
    // Healing `Land` lets crash recovery recognize `landing_marked` and finish.
    c.hub.heal(Call::Land);
    c.pass(now + 3, false);
    assert!(c.hub.merged(REPO, 3).is_some());
}

/// A non-excluded waiting PR reuses `Facts::settled_state` from `read::gather`
/// (`ci::checks`) so `execute::act` does not make an extra `GET /statuses`
/// call when `review-settled` is already `pending`.
#[test]
fn waiting_pr_reuses_read_statuses_without_extra_statuses_get() {
    let c = Case::new();
    // Put a pending check run so the PR enters the full pipeline (`ci::checks`)
    // and waits with `review-settled = pending`.
    c.hub.put_checks(
        &head(3),
        json!([{"id": 1, "name": "ci", "status": "in_progress", "conclusion": null}]),
    );
    let now = jobs::now();
    // Pass 1 has no `review-settled` status yet (`settled_state == None`), so
    // `execute::act` reads `statuses` and writes `review-settled = pending`.
    let pass1_before = c.hub.count(Call::Statuses);
    let r1 = c.pass(now, false);
    assert_eq!(r1[0].error, None, "{r1:?}");
    let pass1_gets = c.hub.count(Call::Statuses) - pass1_before;
    assert_eq!(flow_status_writes(&c, &head(3)), 1);

    // Pass 2 reuses `Facts::settled_state == Some("pending")` from `ci::checks`
    // in `execute::act`, saving 1 `Statuses` GET and making 0 `FlowStatus` POSTs.
    let pass2_before = c.hub.count(Call::Statuses);
    let r2 = c.pass(now + 1, false);
    assert_eq!(r2[0].error, None, "{r2:?}");
    let pass2_gets = c.hub.count(Call::Statuses) - pass2_before;
    assert_eq!(flow_status_writes(&c, &head(3)), 1);
    assert_eq!(pass2_gets + 1, pass1_gets);
}

/// A seated PR whose flow-authored `review-settled = success` can't be
/// revoked (HTTP 422 cap) leaves the train: the train's landing reads that
/// stale success from GitHub, so a seat left standing on it would merge
/// (Codex on Conary#712).
#[test]
fn seated_pr_whose_revoke_is_422_capped_leaves_and_never_lands() {
    let c = train_repo();
    let (_, commit) = seated_and_gating(&c);
    let now = jobs::now();
    c.pass(now + 1, false);
    assert_eq!(joined(&c), 1);
    assert_eq!(
        latest_settled(&c, &head(3)),
        Some(("success".into(), Some(STEWARD.into())))
    );
    // A newer `review-settled` by another account: the flow's own success is
    // no longer the newest, so its grant isn't renewed and its revoke must
    // write, which GitHub refuses for good. The train's landing still reads
    // the steward's older success.
    c.hub.post_status(
        &head(3),
        json!({
            "context": SETTLED,
            "state": "success",
            "description": "outsider settled status",
            "creator": {"login": "outsider", "id": crate::sim::id("outsider"), "type": "User"}
        }),
    );
    c.hub
        .refuse_status(On::from(Call::FlowStatus).with(&head(3)), 422, CAP_MESSAGE);
    gate(&c, &commit, "success");

    let r = c.pass(now + 2, false);
    assert!(c.hub.merged(REPO, 3).is_none(), "{r:?}");
    assert_eq!(c.hub.count(Call::Land), 0);
    assert_eq!(r[0].next.as_ref().unwrap().step, Step::LeaveTrain, "{r:?}");
    assert_eq!(joined(&c), 0, "a capped revoke must vacate the seat");
    assert!(c.record().is_capped(&head(3), SETTLED));
    assert_eq!(cap_comments(&c, 3).len(), 1);

    let writes = flow_status_writes(&c, &head(3));
    for i in 3..6 {
        let r = c.pass(now + i, false);
        assert_eq!(r[0].error, None, "pass {i}: {r:?}");
        assert!(c.hub.merged(REPO, 3).is_none());
        assert_eq!(joined(&c), 0);
    }
    assert_eq!(flow_status_writes(&c, &head(3)), writes);
    assert_eq!(cap_comments(&c, 3).len(), 1);
}

/// A train status write in the train's step that meets the 422 cap neither
/// lands the PR nor wedges the train in an error loop: the landing mark GitHub
/// won't take refuses the PR out of the train, and the cap is recorded so it
/// doesn't join again on that head (Codex on Conary#712).
#[test]
fn a_422_capped_landing_mark_refuses_the_pr_and_records_the_cap() {
    let c = train_repo();
    let (_, commit) = seated_and_gating(&c);
    let now = jobs::now();
    c.pass(now + 1, false);
    gate(&c, &commit, "success");
    c.hub
        .refuse_status(On::from(Call::Mark).with(&head(3)), 422, CAP_MESSAGE);

    let r = c.pass(now + 2, false);
    assert_eq!(r[0].error, None, "{r:?}");
    assert!(c.hub.merged(REPO, 3).is_none());
    assert_eq!(c.hub.count(Call::Land), 0);
    assert_eq!(joined(&c), 0, "a capped landing mark must take it out");
    assert!(c.record().is_capped(&head(3), CONTEXT));
    assert_eq!(cap_comments(&c, 3).len(), 1);

    let marks = train_mark_writes(&c, &head(3));
    for i in 3..7 {
        let r = c.pass(now + i, false);
        assert_eq!(r[0].error, None, "pass {i}: {r:?}");
        assert!(c.hub.merged(REPO, 3).is_none());
        assert_eq!(joined(&c), 0, "pass {i}");
    }
    assert_eq!(c.hub.count(Call::Land), 0);
    assert_eq!(train_mark_writes(&c, &head(3)), marks);
    assert_eq!(cap_comments(&c, 3).len(), 1);
}

/// When the last candidate stopped while landing (broken-green with an
/// unfinished landing whose PR has since closed) and resetting its old landing
/// mark hits the 422 status cap, `stopped_landing` forwards `Marked::Capped`
/// into `stepped.capped` so the flow records it, comments once, and stops
/// retrying the guaranteed-failing write on subsequent empty-queue passes
/// (Codex on Conary#712).
#[test]
fn stopped_landing_records_422_cap_and_stops_retrying() {
    let c = train_repo();
    let (id, commit) = seated_and_gating(&c);
    let now = jobs::now();
    c.pass(now + 1, false);
    gate(&c, &commit, "success");
    // Open the landing by writing `Mark::Landing`, then fail the merge so
    // `head(3)` still says it's landing.
    c.hub.fail(Call::Land);
    c.pass(now + 2, false);
    c.hub.heal(Call::Land);
    assert_eq!(
        c.hub
            .statuses(REPO, &head(3))
            .unwrap()
            .into_iter()
            .find(|s| s.context == CONTEXT)
            .map(|s| s.state),
        Some("success".into())
    );

    // Close the PR with no other queued PRs and refuse further `conary/train`
    // writes at the 422 cap.
    c.hub.edit_pull(REPO, 3, |p| p["state"] = json!("closed"));
    let marks_before = train_mark_writes(&c, &head(3));
    c.hub
        .refuse_status(On::from(Call::Mark).with(&head(3)), 422, CAP_MESSAGE);

    let r1 = c.pass(now + 3, false);
    assert!(r1.is_empty(), "closed PR leaves no open PR reports: {r1:?}");
    assert!(matches!(
        super::flow_pass_train::state(&c, id),
        conary_core::ledger::State::Broken { green: true, .. }
    ));
    assert_eq!(train_mark_writes(&c, &head(3)), marks_before + 1);
    assert!(c.record().is_capped(&head(3), CONTEXT));
    assert_eq!(cap_comments(&c, 3).len(), 1);

    // Subsequent passes with the broken-green candidate still on top make 0 new
    // `Call::Mark` POSTs and post no duplicate cap comments.
    for i in 4..8 {
        let r = c.pass(now + i, false);
        assert!(r.is_empty(), "pass {i}: {r:?}");
    }
    assert_eq!(train_mark_writes(&c, &head(3)), marks_before + 1);
    assert_eq!(cap_comments(&c, 3).len(), 1);
}

/// When `Mark::Landing` succeeds on `head(3)`, `Call::Land` is refused, and
/// resetting the mark via `Mark::Refused` hits the 422 cap, the old `success`
/// status lingers on `head(3)`. After the PR pushes a new commit and rejoins
/// while the broken-green candidate is still the latest candidate, `open_landing`
/// does not mistake the stale old-head marker for an active landing (Codex on
/// Conary#712).
#[test]
fn capped_refused_landing_does_not_block_leaving_after_new_head() {
    let c = train_repo();
    let (id, commit) = seated_and_gating(&c);
    let now = jobs::now();
    c.pass(now + 1, false);
    gate(&c, &commit, "success");

    // `Mark::Landing` succeeds, then the head hits GitHub's permanent 422 cap
    // right as `Call::Land` is refused so both `Mark::Refused` and
    // `stopped_landing`'s reset fail with 422 and `Mark::Landing` stays up.
    c.hub.refuse(REPO, 3, "blocked");
    let capped_sha = head(3);
    c.hub.race(Call::Land, move |h| {
        h.refuse_status(On::from(Call::Mark).with(&capped_sha), 422, CAP_MESSAGE);
    });
    let r = c.pass(now + 2, false);
    assert_eq!(r[0].error, None, "{r:?}");
    assert_eq!(joined(&c), 0);
    assert!(c.record().is_capped(&head(3), CONTEXT));
    assert!(matches!(
        super::flow_pass_train::state(&c, id),
        conary_core::ledger::State::Broken { green: true, .. }
    ));
    assert_eq!(
        c.hub
            .statuses(REPO, &head(3))
            .unwrap()
            .into_iter()
            .find(|s| s.context == CONTEXT)
            .map(|s| s.state),
        Some("success".into())
    );

    // Push a new head, review cleanly, and seat PR 3 via a single-PR pass (no step)
    // so `id` remains `landing_candidate`.
    c.hub.push(REPO, 3, &head(4));
    c.hub.refresh_flow(REPO, 3);
    c.good_ci(&head(4));
    c.clean_review();
    c.hub.new_pass();
    {
        let mut store = c.store.borrow_mut();
        let pass = Pass {
            config: &c.config,
            policy: &c.policy,
            root: c.dir.path(),
            launcher: &c.deferred,
            now: now + 3,
            dry_run: false,
            ledger: None,
        };
        let reports = pass
            .run(&c.hub, &REPO.parse().unwrap(), Some(3), Some(&mut store))
            .unwrap();
        drop(store);
        assert_eq!(joined(&c), 1, "{reports:?}");
    }

    // Even plain `crate::train::leave` (with `is_capped = false`) must vacate
    // cleanly rather than returning `Leaving::Landing(3)`.
    {
        let mut store = c.store.borrow_mut();
        let config = crate::flow::ledger::config(&c.config.settings);
        let left = crate::train::leave(
            &mut store,
            &c.hub,
            &c.hub,
            &config,
            &REPO.parse().unwrap(),
            3,
            conary_core::op::Left::Unready,
        )
        .unwrap();
        assert_eq!(left, crate::train::Leaving::Left);
    }
    assert_eq!(joined(&c), 0);
}

/// When `stopped_landing` hit 422 resetting a still-seated PR's `Mark::Landing`,
/// `leave_checked` consults the recorded cap so `open_landing_checked` treats
/// the capped marker as settled and vacates the PR cleanly without extra writes
/// (Codex on Conary#712).
#[test]
fn stopped_landing_cap_does_not_block_vacating_the_seated_pr() {
    let c = train_repo();
    super::flow_pass_slots::another(&c, 5);
    c.hub
        .post_status(&head(5), json!({"context": "machine", "state": "success"}));
    let now = jobs::now();
    c.pass(now, false);
    assert_eq!(joined(&c), 2);
    let (id, commit) = super::flow_pass_train::in_flight(&c).unwrap();
    gate(&c, &commit, "success");

    // `Mark::Landing` succeeds on `head(3)`, then `Call::Land` fails.
    c.hub.fail(Call::Land);
    c.pass(now + 1, false);
    c.hub.heal(Call::Land);
    assert_eq!(
        super::flow_pass_train::state(&c, id),
        conary_core::ledger::State::Green
    );

    // PR 5 pushes a new head so candidate `id` breaks (`Broken { green: true }`)
    // while PR 3 stays seated at `head(3)`; `head(3)` hits 422 on status writes.
    c.hub.push(REPO, 5, &head(55));
    {
        let mut store = c.store.borrow_mut();
        let config = crate::flow::ledger::config(&c.config.settings);
        crate::ingest::pull(&mut store, &c.hub, &config, &REPO.parse().unwrap(), 5).unwrap();
    }
    assert!(matches!(
        super::flow_pass_train::state(&c, id),
        conary_core::ledger::State::Broken { green: true, .. }
    ));

    let marks_before = train_mark_writes(&c, &head(3));
    c.hub
        .refuse_status(On::from(Call::Mark).with(&head(3)), 422, CAP_MESSAGE);
    // Record the 422 cap on `head(3)` (e.g. from a prior `stopped_landing`
    // pass) while `id` (`Broken { green: true }`) is still `landing_candidate`
    // and PR 3 is still seated at `head(3)` with `Mark::Landing` on GitHub.
    {
        let data = Data::open(c.dir.path(), &REPO.parse().unwrap()).unwrap();
        let mut rec = data.load(3).unwrap();
        crate::flow::status::record_cap(
            &c.hub,
            REPO,
            3,
            &head(3),
            CONTEXT,
            SETTLED,
            &c.config.settings.flow_authors,
            &data,
            &mut rec,
        )
        .unwrap();
    }
    assert!(c.record().is_capped(&head(3), CONTEXT));
    assert_eq!(cap_comments(&c, 3).len(), 1);
    // Without cap awareness, plain `open_landing` would still consider
    // `head(3)` an open landing blocking PR 3 from leaving.
    assert!(
        crate::train::open_landing(&c.store.borrow(), &c.hub, &REPO.parse().unwrap())
            .unwrap()
            .is_some()
    );

    // Putting PR 3 on hold forces `execute::act` (`Step::LeaveTrain`) ->
    // `leave_checked` to vacate PR 3 before `train::step` runs. It must vacate
    // cleanly with 0 `Call::Mark` writes and leave `id` free of seated PRs.
    c.hub.label(REPO, 3, &["hold"]);
    let r = c.pass(now + 2, false);
    assert_eq!(r[0].error, None, "{r:?}");
    assert_eq!(joined(&c), 0);
    assert_eq!(train_mark_writes(&c, &head(3)), marks_before);
    assert_eq!(cap_comments(&c, 3).len(), 1);

    let r2 = c.pass(now + 3, false);
    assert_eq!(r2[0].error, None, "{r2:?}");
    assert_eq!(joined(&c), 0);
    assert_eq!(train_mark_writes(&c, &head(3)), marks_before);
}

/// When an unseated PR already carries a flow-authored `review-settled = success`
/// and a non-granting decision (such as a newly added `hold`) hits HTTP 422
/// while revoking it, non-cleanup decisions must block into `CAP_WAIT` rather
/// than proceeding while the stale `success` remains visible on GitHub
/// (Codex P1 on Conary#712).
#[test]
fn unseated_pr_whose_revoke_is_422_capped_waits_for_cap() {
    let c = Case::new();
    c.clean_review();
    c.hub.post_status(
        &head(3),
        json!({
            "context": SETTLED,
            "state": "success",
            "description": "prior settled grant",
            "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "Bot"}
        }),
    );
    c.hub
        .refuse_status(On::from(Call::FlowStatus).with(&head(3)), 422, CAP_MESSAGE);
    let now = jobs::now();

    // Pass 1: a newly added `hold` tries to revoke `review-settled` -> 422 cap.
    // Even though `hold` isn't a grant step, the old `success` remains visible,
    // so execution blocks on `CAP_WAIT` and records the cap.
    c.hub.label(REPO, 3, &["hold"]);
    let r1 = c.pass(now, false);
    assert_eq!(r1[0].error, None, "{r1:?}");
    let next1 = r1[0].next.as_ref().unwrap();
    assert_eq!(next1.step, Step::Wait { until: None });
    assert_eq!(next1.description, crate::flow::status::CAP_WAIT);
    assert!(c.record().is_capped(&head(3), SETTLED));
    assert_eq!(flow_status_writes(&c, &head(3)), 1);
    assert_eq!(cap_comments(&c, 3).len(), 1);
    assert!(c.hub.merged(REPO, 3).is_none());

    // Pass 2: remove `hold` and post failing CI so `decide` would normally
    // launch a fix worker (`Step::HandFix`), then verify `CAP_WAIT` still
    // blocks non-cleanup work without launching workers or retrying status POSTs.
    c.hub.label(REPO, 3, &[]);
    c.hub.ci(&head(3), &[("check", "failure")]);
    let r2 = c.pass(now + 1, false);
    assert_eq!(r2[0].error, None, "{r2:?}");
    let next2 = r2[0].next.as_ref().unwrap();
    assert_eq!(next2.step, Step::Wait { until: None });
    assert_eq!(next2.description, crate::flow::status::CAP_WAIT);
    assert!(c.deferred.0.borrow().is_empty(), "{r2:?}");
    assert_eq!(flow_status_writes(&c, &head(3)), 1);
    assert_eq!(cap_comments(&c, 3).len(), 1);

    // Pass 3 (dry-run): agrees on `Step::Wait` + `CAP_WAIT`.
    let r3 = c.pass(now + 2, true);
    let next3 = r3[0].next.as_ref().unwrap();
    assert_eq!(next3.step, Step::Wait { until: None });
    assert_eq!(next3.description, crate::flow::status::CAP_WAIT);

    // Pass 4: pushing a new commit lifts the cap and writes `review-settled` normally.
    c.hub.push(REPO, 3, &head(4));
    c.hub.refresh_flow(REPO, 3);
    c.hub.label(REPO, 3, &["hold"]);
    let r4 = c.pass(now + 3, false);
    assert_eq!(r4[0].error, None, "{r4:?}");
    assert_eq!(flow_status_writes(&c, &head(4)), 1);
    assert_eq!(
        latest_settled(&c, &head(4)),
        Some(("pending".into(), Some(STEWARD.into())))
    );
}

/// Retrying after a transient merge failure reuses the existing exact
/// flow-authored `Mark::Landing` status instead of posting unconditionally and
/// hitting a 422 cap on slot 1,000 (Codex P2 on Conary#712).
#[test]
fn retry_after_transient_merge_failure_reuses_exact_landing_mark() {
    let c = train_repo();
    let (id, commit) = seated_and_gating(&c);
    let now = jobs::now();
    c.pass(now + 1, false);
    gate(&c, &commit, "success");

    // Pass 1 writes `Mark::Landing` with `landing with candidate {id}`, then
    // `Call::Land` fails transiently.
    c.hub.fail(Call::Land);
    c.pass(now + 2, false);
    c.hub.heal(Call::Land);
    let landing_desc = format!("landing with candidate {id}");
    let landing_writes = || {
        c.hub
            .asked(Call::Mark)
            .iter()
            .filter(|args| args.iter().any(|a| a == &landing_desc))
            .count()
    };
    assert_eq!(landing_writes(), 1);

    // Simulate slot #1,000 having just been used by that `Mark::Landing`: any
    // new `Call::Mark` POST on `head(3)` would fail with 422.
    c.hub
        .refuse_status(On::from(Call::Mark).with(&head(3)), 422, CAP_MESSAGE);
    let r = c.pass(now + 3, false);
    assert_eq!(r[0].error, None, "{r:?}");
    assert!(
        c.hub.merged(REPO, 3).is_some(),
        "retry should merge cleanly"
    );
    assert_eq!(
        landing_writes(),
        1,
        "retry must reuse the existing exact landing mark"
    );
}
