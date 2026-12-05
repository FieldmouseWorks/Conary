//! A carried judgment lands its PR only on its own attested receipt, on the
//! head it judged, as a judgment of the head now would on its own; the head
//! now's CI and negative run bind it as they bind any landing.
use super::flow_carry::CHANGE;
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
