//! A carried judgment lands its PR only on its own attested receipt, on the
//! head it judged, as a judgment of the head now would on its own; the head
//! now's CI and negative run bind it as they bind any landing.
use super::flow_carry::{BASE_ABOVE, CHANGE, PR_SHIFTED, PR_THEN};
use super::flow_pass_case::{Case, REPO};
use super::flow_pass_review::needs_judge;
use super::{TRUNK, head};
use crate::api::Source;
use crate::flow::*;
use conary_core::plugin::Task;

/// PR 3, written by an engine the machine has judged, judged `verdict` on
/// its head for every reason, its receipt there when `attest`; then GitHub
/// merges the moved base into it. The judged revision, what it was judged
/// on, and the head now.
fn moved(c: &mut Case, verdict: Judgment, attest: bool) -> (Revision, Basis, String) {
    c.clean_review();
    needs_judge(c);
    let judged = Revision::from(&c.hub.pull(REPO, 3).unwrap());
    assert_eq!(judged.head, head(3));
    let basis = super::judged_for_everything(&c.hub, REPO);
    c.judgment_on(1, verdict, attest, basis.clone());
    let tip = c.hub.add(TRUNK, "base-1");
    c.hub.touch("base-1", &["docs/base.md"]);
    c.hub.set_branch(REPO, "main", &tip);
    let now = c.hub.update_branch(REPO, 3, &[]);
    c.hub.refresh_flow(REPO, 3);
    c.good_ci_from(&tip, &now);
    c.clean_review();
    c.hub.flow_diff(&tip, &judged.head, CHANGE);
    c.hub.flow_diff(&tip, &now, CHANGE);
    (judged, basis, now)
}

/// The heads the pass asked a judge of.
fn judged_heads(c: &Case) -> Vec<String> {
    c.deferred
        .0
        .borrow()
        .iter()
        .filter_map(
            |path| match crate::flow::jobs::invocation(path).unwrap().task {
                Task::Judge { head, .. } => Some(head),
                _ => None,
            },
        )
        .collect()
}

#[test]
fn a_carried_judgment_lands_only_on_its_receipt_on_the_head_it_judged() {
    for receipt in ["on the judged head", "on the head now", "nowhere"] {
        let mut c = Case::new();
        let (judged, basis, now) = moved(&mut c, Judgment::Pass, receipt == "on the judged head");
        if receipt == "on the head now" {
            c.sign_check(
                &now,
                "conary/judgment",
                Some(&judgment_receipt_by(
                    &judged,
                    1,
                    Some(Judgment::Pass),
                    Some(&super::judge_provenance()),
                    Some(&basis),
                )),
            );
        }
        let report = c.pass(crate::flow::jobs::now(), false);
        assert_eq!(report[0].error, None, "{receipt}");
        let lands = receipt == "on the judged head";
        assert_eq!(c.hub.pull(REPO, 3).unwrap().is_merged(), lands, "{receipt}");
        if !lands {
            assert!(
                matches!(report[0].next.as_ref().unwrap().step, Step::Wait { .. }),
                "{receipt}: {:?}",
                report[0].next
            );
        }
        assert_eq!(judged_heads(&c), Vec::<String>::new(), "{receipt}");
    }
}

#[test]
fn an_r2_change_raised_on_record_asks_a_judge_of_the_head_now() {
    let mut c = Case::new();
    let repo = REPO.parse().unwrap();
    let data = Data::open(c.dir.path(), &repo).unwrap();
    let mut record = Record::default();
    record.memory.raised.insert("r2".into());
    data.save(3, &record).unwrap();
    drop(data);
    let (_, _, now) = moved(&mut c, Judgment::Pass, true);
    let report = c.pass(crate::flow::jobs::now(), false);
    // Permission to ask is read again as the decision read it: raised
    // before any judgment carries, so none does then either.
    assert_eq!(report[0].error, None);
    assert!(!c.hub.pull(REPO, 3).unwrap().is_merged());
    assert!(
        matches!(
            &report[0].next.as_ref().unwrap().step,
            Step::Judge(why) if why.contains(&Trigger::R2)
        ),
        "{:?}",
        report[0].next
    );
    assert_eq!(judged_heads(&c), vec![now]);
}

#[test]
fn a_carried_owner_verdict_is_permitted_only_on_the_owners_approval() {
    let mut c = Case::new();
    moved(&mut c, Judgment::Owner, true);
    // Permission is read apart from the decision, which waits on it too.
    let refused = super::flow_pass_r4::authorized(&c).unwrap_err();
    assert!(refused.contains("approval is required"), "{refused}");
    c.approve();
    assert_eq!(super::flow_pass_r4::authorized(&c), Ok(()));
}

#[test]
fn a_carried_clean_review_lands_a_base_merged_pr_without_asking_for_review() {
    let c = Case::new();
    c.clean_review();
    let reviewed = head(3);
    let tip = c.hub.add(TRUNK, "base-1");
    c.hub.touch("base-1", &["docs/base.md"]);
    c.hub.set_branch(REPO, "main", &tip);
    let now = c.hub.update_branch(REPO, 3, &[]);
    c.hub.refresh_flow(REPO, 3);
    c.good_ci_from(&tip, &now);
    c.hub.flow_diff(&tip, &reviewed, CHANGE);
    c.hub.flow_diff(&tip, &now, CHANGE);

    let comments_before = c.hub.comments(REPO, 3).unwrap().len();
    let report = c.pass(crate::flow::jobs::now(), false);
    assert_eq!(report[0].error, None);
    assert!(c.hub.pull(REPO, 3).unwrap().is_merged());
    // No review ask comment was posted.
    assert_eq!(c.hub.comments(REPO, 3).unwrap().len(), comments_before);
}

#[test]
fn a_carried_clean_review_refuses_to_land_when_scope_changes_before_merge() {
    for cause in ["late thread", "late diff failure"] {
        let c = Case::new();
        c.clean_review();
        let reviewed = head(3);
        let tip = c.hub.add(TRUNK, "base-1");
        c.hub.touch("base-1", &["docs/base.md"]);
        c.hub.set_branch(REPO, "main", &tip);
        let now = c.hub.update_branch(REPO, 3, &[]);
        c.hub.refresh_flow(REPO, 3);
        c.good_ci_from(&tip, &now);
        c.hub.flow_diff(&tip, &reviewed, CHANGE);
        c.hub.flow_diff(&tip, &now, CHANGE);
        // Trigger after the initial decision read, during evidence::authorize
        // (which calls MergeBase), right before scope::current re-reads.
        let head_now = now.clone();
        c.hub
            .race(crate::sim::Call::MergeBase, move |h| match cause {
                "late thread" => h.flow_thread(REPO, 3, "late-thread", false),
                _ => h.fail(crate::sim::Call::Diff.with(&head_now)),
            });
        let report = c.pass(crate::flow::jobs::now(), false);
        assert!(!c.hub.pull(REPO, 3).unwrap().is_merged(), "{cause}");
        assert!(report[0].error.is_some(), "{cause}: {report:?}");
    }
}

#[test]
fn a_shifted_hunk_base_merge_carries_both_review_and_judgment_to_landing() {
    let mut c = Case::new();
    c.clean_review();
    needs_judge(&mut c);
    let judged = Revision::from(&c.hub.pull(REPO, 3).unwrap());
    let basis = super::judged_for_everything(&c.hub, REPO);
    c.judgment_on(1, Judgment::Pass, true, basis);

    let tip = c.hub.add(TRUNK, "base-1");
    c.hub.touch("base-1", &["src/lib.rs"]);
    c.hub.set_branch(REPO, "main", &tip);
    let now = c.hub.update_branch(REPO, 3, &[]);
    c.hub.refresh_flow(REPO, 3);
    c.good_ci_from(&tip, &now);
    c.hub.flow_diff(&tip, &judged.head, PR_THEN);
    c.hub.flow_diff(&tip, &now, PR_SHIFTED);
    c.hub.flow_diff(TRUNK, &tip, BASE_ABOVE);

    let comments_before = c.hub.comments(REPO, 3).unwrap().len();
    let report = c.pass(crate::flow::jobs::now(), false);
    assert_eq!(report[0].error, None);
    assert!(c.hub.pull(REPO, 3).unwrap().is_merged());
    assert_eq!(judged_heads(&c), Vec::<String>::new());
    assert_eq!(c.hub.comments(REPO, 3).unwrap().len(), comments_before);
}
