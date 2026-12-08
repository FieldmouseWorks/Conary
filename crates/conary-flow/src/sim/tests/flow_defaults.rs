//! Conary's flow defaults name no machine and start no paid work (#378): a
//! machine's values come from its own configuration, and an unset one leaves
//! its step waiting.
use super::flow_case::Case;
use crate::flow::*;
use crate::sim::{REMI, STEWARD};
use serde_json::json;

#[test]
fn defaults_name_no_machine_and_start_no_paid_work() {
    // Every field is named, so a new setting can't join without a say here.
    let Settings {
        train,
        train_size: _,
        job_login,
        proof_slots,
        proof_timeout: _,
        job_timeout: _,
        judge_engines,
        reviewers: _,
        review_adapter,
        review_authors,
        flow_authors,
        settled_context,
        verdict_authors,
        judge_key,
        judge_key_file,
        major_key,
        major_key_file,
        bot_emails,
        renovate_email,
        renovate_login,
        hold_label: _,
        priority_labels: _,
        default_priority: _,
        red_fix_branch,
        owner_label,
        stage_labels,
        people,
        require_ci,
        proofs,
        settle_delay: _,
        handoff_after: _,
        session_handoff_after: _,
        rounds: _,
        fix_growth,
        disputed_p2,
        review_shape,
        review_blocks: _,
        stall_after: _,
        hold_stall_after: _,
        train_stall_after: _,
        renovate_run: _,
        renovate_sweep,
        renovate_lock_wait,
        deferred,
        producers,
        required,
    } = Settings::default();
    // Spenders: off or zero.
    assert!(!train);
    assert_eq!(proof_slots, Some(0));
    assert!(proofs.is_empty());
    assert!(!renovate_sweep);
    assert_eq!(renovate_lock_wait, RenovateLockWait::default());
    assert_eq!(settled_context, SETTLED);
    assert_eq!(settled_context, "review-settled");
    assert!(deferred.checks.is_empty());
    // Nothing breaks a loop the owner didn't ask to, and a disputed P2
    // blocks, as it always has.
    assert_eq!(fix_growth, None);
    assert_eq!(disputed_p2, Disputed::Block);
    // The review loop keeps its open-ended shape until a repository opts
    // into the two-pass one.
    assert_eq!(review_shape, ReviewShape::Rounds);
    // Gates stay closed.
    assert!(require_ci);
    // No machine's accounts, people, keys, label or engines.
    assert_eq!(job_login, None);
    assert!(judge_engines.is_empty());
    assert!(review_authors.is_empty() && flow_authors.is_empty());
    assert!(verdict_authors.is_empty());
    assert!(judge_key.is_none() && major_key.is_none());
    assert!(judge_key_file.is_none() && major_key_file.is_none());
    // No producer is trusted, so no proof's run reads as its result.
    assert_eq!(producers, Default::default());
    // No check is required attested until the evidence names one.
    assert!(required.is_empty());
    assert!(bot_emails.is_empty());
    assert_eq!((renovate_email, renovate_login), (None, None));
    assert_eq!(review_adapter, ReviewAdapter::Conary);
    assert_eq!(red_fix_branch, DEFAULT_RED_FIX_BRANCH);
    assert_eq!(red_fix_branch, "conary/red-");
    assert!(!red_fix_branch.contains("autoland"));
    assert_eq!(owner_label, None);
    assert_eq!(stage_labels, StageLabels::default());
    assert_eq!(stage_labels.owner, "waiting: owner");
    assert!(!stage_labels.owner.contains("Peter"));
    assert!(people.is_empty());
}

#[test]
fn zero_proof_slots_start_no_proof_of_any_recipe() {
    for recipe in [
        Recipe::Run(vec!["true".into()]),
        Recipe::Build("checks.proof".into()),
    ] {
        let mut c = Case::new();
        c.settings.proofs.insert("proof".into(), recipe.clone());
        c.settings.proof_slots = Some(1);
        assert_eq!(c.view(800).step, Step::Prepare, "{recipe:?}");
        c.programs();
        assert_eq!(c.view(800).step, Step::Prove, "{recipe:?}");
        c.settings.proof_slots = Settings::default().proof_slots;
        let next = c.view(800);
        assert_eq!(
            (next.stage, next.step),
            (Stage::ProofSlot, Step::Wait { until: None }),
            "{recipe:?}"
        );
    }
}

#[test]
fn an_unset_owner_label_leaves_the_owner_step_waiting_unlisted() {
    let mut c = Case::new();
    c.secret();
    c.judge("owner");
    assert_eq!(c.view(4000).step, Step::ListOwner(Door::Judge));
    c.settings.owner_label = None;
    let next = c.view(4000);
    assert_eq!(
        (next.stage, next.step),
        (Stage::Owner, Step::Wait { until: None })
    );
    assert!(next.description.contains("no owner label"));
}

#[test]
fn no_review_author_asks_for_no_review() {
    let mut c = Case::new();
    c.hub.remove_flow_reviews(REMI, 3);
    assert!(matches!(c.view(4000).step, Step::AskReview(_)));
    // With no account whose review counts, no review it asks for could
    // ever be read.
    c.settings.review_authors.clear();
    let next = c.view(4000);
    assert_eq!(
        (next.stage, next.step),
        (Stage::Review, Step::Wait { until: None })
    );
}

#[test]
fn the_train_status_counts_from_the_configured_steward_alone() {
    for author in [STEWARD, "other-steward[bot]"] {
        let mut c = Case::new();
        c.settings.flow_authors = [crate::sim::account("other-steward[bot]")].into();
        c.hub.put_statuses(
            &c.scope().head,
            json!([{"context":"conary/train","state":"failure","creator":{"login":author, "id": crate::sim::id(author),"type":"Bot"}}]),
        );
        let counted = c
            .facts()
            .checks
            .iter()
            .any(|k| k.name == "conary/train" && k.state == Ci::Red);
        assert_eq!(counted, author == "other-steward[bot]", "{author}");
    }
}
