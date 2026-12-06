//! A clean review carries to a head whose own change didn't move: the reviewed
//! head with only merges of its base on top, its diff from its base the
//! reviewed head's byte for byte (`flow::carry::kept`), under the same base.
//! Findings, unresolved threads, a running review, a changed base, an edited
//! description, or any degraded read never carries.
use super::flow_carry::{
    BASE_ABOVE, BASE_OVERLAP, CHANGE, MODE_ONLY, PR_SHIFTED, PR_THEN, RENAME_ONLY,
};
use super::flow_case::Case;
use super::{TRUNK, head};
use crate::api::Source;
use crate::flow::*;
use crate::sim::{Call, REMI};

/// A cleanly reviewed PR whose base branch moved on, before its head moves.
struct Reviewed {
    c: Case,
    /// The head that received the clean review.
    reviewed: String,
    /// The base branch's tip now.
    tip: String,
}

/// PR 3 reviewed with `verdict` at timestamp `at`, then its base moves on by a
/// change to a file of the base's own.
fn reviewed(verdict: Verdict, at: u64) -> Reviewed {
    reviewed_with(verdict, at, |_| {})
}

/// [`reviewed`], `prepare`d before the review is posted.
fn reviewed_with(verdict: Verdict, at: u64, prepare: impl FnOnce(&mut Case)) -> Reviewed {
    let mut c = Case::new();
    c.hub.remove_flow_reviews(REMI, 3);
    prepare(&mut c);
    let reviewed = c.scope().head;
    c.hub.flow_review(REMI, 3, verdict, at);
    let tip = c.hub.add(TRUNK, "base-1");
    c.hub.touch("base-1", &["docs/base.md"]);
    c.hub.set_branch(REMI, "main", &tip);
    Reviewed { c, reviewed, tip }
}

/// Put PR 3 at `head` with green CI and no fresh review, setting GitHub's diffs
/// from the current base tip for both the reviewed head and `head`.
fn moved_to(r: &Reviewed, head: &str, diff: &str) {
    r.c.hub.push(REMI, 3, head);
    r.c.hub.refresh_flow(REMI, 3);
    r.c.ci("success");
    r.c.hub.flow_diff(&r.tip, &r.reviewed, CHANGE);
    r.c.hub.flow_diff(&r.tip, head, diff);
}

/// A cleanly reviewed PR with the moved base merged into it and its diff
/// unchanged; no fresh review has run on the merge head.
fn updated() -> Reviewed {
    let r = reviewed(Verdict::Clean, 100);
    let now = r.c.hub.update_branch(REMI, 3, &[]);
    moved_to(&r, &now, CHANGE);
    r
}

#[test]
fn a_base_merge_only_head_keeps_its_clean_review_and_asks_no_review() {
    let mut r = updated();
    let f = r.c.facts();
    assert_ne!(f.revision.head, r.reviewed);
    let rev = &f.reviewers["reviewer"];
    assert_eq!(rev.verdict, Some(Verdict::Clean));
    assert_eq!(rev.at, 100);
    assert!(rev.source.is_some());
    assert!(!rev.changed);
    assert_eq!(r.c.pass(4000).step, Step::Merge);

    // Merged again as the base moves on again: still carries the clean review.
    let tip = r.c.hub.add(&r.tip, "base-2");
    r.c.hub.touch("base-2", &["docs/more.md"]);
    r.c.hub.set_branch(REMI, "main", &tip);
    r.tip = tip;
    let again = r.c.hub.update_branch(REMI, 3, &[]);
    moved_to(&r, &again, CHANGE);
    assert_eq!(
        r.c.facts().reviewers["reviewer"].verdict,
        Some(Verdict::Clean)
    );
    assert_eq!(r.c.pass(4001).step, Step::Merge);
}

#[test]
fn neutral_marker_adapter_carries_clean_review_across_base_merge() {
    const REVIEWER: &str = "review-bot[bot]";
    let mut c = Case::new();
    c.hub.remove_flow_reviews(REMI, 3);
    c.settings.review_adapter = ReviewAdapter::Conary;
    c.settings.review_authors = [crate::sim::account(REVIEWER)].into();
    let reviewed = c.scope().head;
    let state = serde_json::json!({
        "commit_sha": reviewed,
        "status": "completed",
        "has_any_findings": false,
    });
    c.hub.flow_comment(
        REMI,
        3,
        REVIEWER,
        &format!("<!-- conary-review-state:v1 {state} -->\n\nReview Summary"),
    );
    let tip = c.hub.add(TRUNK, "base-1");
    c.hub.touch("base-1", &["docs/base.md"]);
    c.hub.set_branch(REMI, "main", &tip);
    let now = c.hub.update_branch(REMI, 3, &[]);
    c.hub.refresh_flow(REMI, 3);
    c.ci("success");
    c.hub.flow_diff(&tip, &reviewed, CHANGE);
    c.hub.flow_diff(&tip, &now, CHANGE);

    let f = c.facts();
    assert_eq!(f.reviewers["reviewer"].verdict, Some(Verdict::Clean));
    assert_eq!(c.pass(4000).step, Step::Merge);
}

#[test]
fn an_own_change_or_rebase_does_not_carry_a_clean_review() {
    // Baseline: a base-merge-only head carries; an own commit or rebase does not.
    assert_eq!(
        updated().c.facts().reviewers["reviewer"].verdict,
        Some(Verdict::Clean)
    );
    for why in ["a commit", "a commit, then the base merged", "a rebase"] {
        let r = reviewed(Verdict::Clean, 100);
        let now = match why {
            "a commit" => r.c.hub.add(&r.reviewed, "own-1"),
            "a commit, then the base merged" => {
                let own = r.c.hub.add(&r.reviewed, "own-1");
                r.c.hub.push(REMI, 3, &own);
                r.c.hub.update_branch(REMI, 3, &[])
            }
            _ => r.c.hub.change(&head(4), &r.tip, &r.reviewed),
        };
        moved_to(&r, &now, CHANGE);
        let f = r.c.facts();
        assert_eq!(f.reviewers["reviewer"].verdict, None, "{why}");
        let next = r.c.view(4000);
        assert_eq!(next.stage, Stage::Review, "{why}: {next:?}");
        assert!(
            matches!(next.step, Step::AskReview(_) | Step::Wait { .. }),
            "{why}: {next:?}"
        );
    }
}

#[test]
fn a_merge_whose_diff_differs_or_hides_content_does_not_carry_a_clean_review() {
    // Baseline: an unchanged whole text diff carries.
    assert_eq!(
        updated().c.facts().reviewers["reviewer"].verdict,
        Some(Verdict::Clean)
    );
    let edited = CHANGE.replace("+fn b() {}", "+fn b() { todo!() }");
    let moved = CHANGE.replace("@@ -1,2 +1,3 @@", "@@ -7,2 +7,3 @@");
    let base_changed = CHANGE.replace("index 1111111..", "index 3333333..");
    let binary = "diff --git a/src/lib.rs b/src/lib.rs\n\
         index 1111111..2222222 100644\n\
         Binary files a/src/lib.rs and b/src/lib.rs differ\n";

    for (why, edits, reviewed_diff, now_diff, base_file) in [
        (
            "a merge that edited the PR's line",
            &["edit-1"][..],
            CHANGE,
            edited.as_str(),
            None,
        ),
        (
            "a merge that moved the PR's line",
            &["edit-1"],
            CHANGE,
            moved.as_str(),
            None,
        ),
        (
            "a base that changed the PR's file",
            &[],
            CHANGE,
            base_changed.as_str(),
            None,
        ),
        ("a binary file", &[], binary, binary, None),
        (
            "a mode change alone with base edit",
            &[],
            MODE_ONLY,
            MODE_ONLY,
            Some("src/lib.rs"),
        ),
        (
            "a rename alone with base edit",
            &[],
            RENAME_ONLY,
            RENAME_ONLY,
            Some("src/old.rs"),
        ),
    ] {
        let r = reviewed(Verdict::Clean, 100);
        if let Some(path) = base_file {
            r.c.hub.touch("base-1", &[path]);
        }
        let now = r.c.hub.update_branch(REMI, 3, edits);
        moved_to(&r, &now, now_diff);
        r.c.hub.flow_diff(&r.tip, &r.reviewed, reviewed_diff);
        let f = r.c.facts();
        assert_eq!(f.reviewers["reviewer"].verdict, None, "{why}");
        assert_eq!(f.reads.met, Vec::new(), "{why}");
        assert_eq!(r.c.view(4000).stage, Stage::Review, "{why}");
    }
}

#[test]
fn non_overlapping_base_edit_and_untouched_rename_or_mode_carry_clean_review() {
    // Non-overlapping base edit in the PR's file shifts the hunk and carries.
    let mut r = reviewed(Verdict::Clean, 100);
    r.c.hub.touch("base-1", &["src/lib.rs"]);
    let now = r.c.hub.update_branch(REMI, 3, &[]);
    moved_to(&r, &now, PR_SHIFTED);
    r.c.hub.flow_diff(&r.tip, &r.reviewed, PR_THEN);
    r.c.hub.flow_diff(TRUNK, &r.tip, BASE_ABOVE);
    let f = r.c.facts();
    assert_eq!(f.reviewers["reviewer"].verdict, Some(Verdict::Clean));
    assert_eq!(f.reads.met, Vec::new());
    assert_eq!(r.c.pass(4000).step, Step::Merge);

    // Overlapping base edit does not carry.
    let r = reviewed(Verdict::Clean, 100);
    r.c.hub.touch("base-1", &["src/lib.rs"]);
    let now = r.c.hub.update_branch(REMI, 3, &[]);
    moved_to(&r, &now, PR_SHIFTED);
    r.c.hub.flow_diff(&r.tip, &r.reviewed, PR_THEN);
    r.c.hub.flow_diff(TRUNK, &r.tip, BASE_OVERLAP);
    let f = r.c.facts();
    assert_eq!(f.reviewers["reviewer"].verdict, None);
    assert_eq!(f.reads.met, Vec::new());
    assert_eq!(r.c.view(4000).stage, Stage::Review);

    // Mode-only and rename-only carry when base touched only `docs/base.md`.
    for (why, diff) in [("mode alone", MODE_ONLY), ("rename alone", RENAME_ONLY)] {
        let mut r = reviewed(Verdict::Clean, 100);
        let now = r.c.hub.update_branch(REMI, 3, &[]);
        moved_to(&r, &now, diff);
        r.c.hub.flow_diff(&r.tip, &r.reviewed, diff);
        let f = r.c.facts();
        assert_eq!(
            f.reviewers["reviewer"].verdict,
            Some(Verdict::Clean),
            "{why}"
        );
        assert_eq!(f.reads.met, Vec::new(), "{why}");
        assert_eq!(r.c.pass(4000).step, Step::Merge, "{why}");
    }

    // Cut base diff degrades and refuses to carry.
    let cut_base = BASE_ABOVE.strip_suffix(" line3\n").unwrap();
    let r = reviewed(Verdict::Clean, 100);
    r.c.hub.touch("base-1", &["src/lib.rs"]);
    let now = r.c.hub.update_branch(REMI, 3, &[]);
    moved_to(&r, &now, PR_SHIFTED);
    r.c.hub.flow_diff(&r.tip, &r.reviewed, PR_THEN);
    r.c.hub.flow_diff(TRUNK, &r.tip, cut_base);
    let f = r.c.facts();
    assert_eq!(f.reviewers["reviewer"].verdict, None);
    assert!(f.reads.met.iter().any(|d| d.what
        == Degraded::Read {
            read: Reading::Diff
        }));
}

#[test]
fn findings_and_running_reviews_never_carry() {
    // Earlier findings (even with resolved threads) or running review never carry.
    for verdict in [Verdict::Findings, Verdict::Running] {
        let r = reviewed(verdict, 100);
        if verdict == Verdict::Findings {
            r.c.answered();
        }
        let now = r.c.hub.update_branch(REMI, 3, &[]);
        moved_to(&r, &now, CHANGE);
        let diffs = r.c.hub.count(Call::Diff);
        let f = r.c.facts();
        assert_eq!(f.reviewers["reviewer"].verdict, None, "{verdict:?}");
        assert_eq!(r.c.hub.count(Call::Diff), diffs, "{verdict:?}");
        assert_eq!(r.c.view(4000).stage, Stage::Review, "{verdict:?}");
    }

    // Earlier clean superseded by newer findings or running on the earlier head never carries.
    for newer in [Verdict::Findings, Verdict::Running] {
        let r = reviewed(Verdict::Clean, 100);
        r.c.hub.flow_review(REMI, 3, newer, 200);
        if newer == Verdict::Findings {
            r.c.answered();
        }
        let now = r.c.hub.update_branch(REMI, 3, &[]);
        moved_to(&r, &now, CHANGE);
        let diffs = r.c.hub.count(Call::Diff);
        let f = r.c.facts();
        assert_eq!(
            f.reviewers["reviewer"].verdict, None,
            "superseded by {newer:?}"
        );
        assert_eq!(r.c.hub.count(Call::Diff), diffs, "superseded by {newer:?}");
    }

    // A running or findings review on the current head is never overwritten by an earlier clean.
    for current in [Verdict::Running, Verdict::Findings] {
        let r = updated();
        r.c.hub.flow_review(REMI, 3, current, 200);
        let diffs = r.c.hub.count(Call::Diff);
        let f = r.c.facts();
        assert_eq!(
            f.reviewers["reviewer"].verdict,
            Some(current),
            "current {current:?}"
        );
        assert_eq!(r.c.hub.count(Call::Diff), diffs, "current {current:?}");
    }

    // Findings on the earlier head later answered and re-reviewed clean on that head DO carry.
    let r = reviewed(Verdict::Findings, 100);
    r.c.answered();
    r.c.hub.flow_review(REMI, 3, Verdict::Clean, 200);
    let now = r.c.hub.update_branch(REMI, 3, &[]);
    moved_to(&r, &now, CHANGE);
    let f = r.c.facts();
    assert_eq!(f.reviewers["reviewer"].verdict, Some(Verdict::Clean));
    assert_eq!(f.reviewers["reviewer"].at, 200);
    assert_eq!(r.c.view(4000).step, Step::Merge);
}

#[test]
fn unresolved_threads_and_requested_changes_block_carrying_clean_review() {
    // Open thread count alone blocks carrying without comparing diffs.
    let r = updated();
    assert_eq!(
        r.c.facts().reviewers["reviewer"].verdict,
        Some(Verdict::Clean)
    );
    r.c.threads(1);
    let diffs = r.c.hub.count(Call::Diff);
    assert_eq!(r.c.facts().reviewers["reviewer"].verdict, None);
    assert_eq!(r.c.hub.count(Call::Diff), diffs);

    // Unresolved thread record blocks carrying.
    let r = updated();
    r.c.hub.flow_thread(REMI, 3, "t1", false);
    let diffs = r.c.hub.count(Call::Diff);
    assert_eq!(r.c.facts().reviewers["reviewer"].verdict, None);
    assert_eq!(r.c.hub.count(Call::Diff), diffs);

    // Native CHANGES_REQUESTED review blocks carrying.
    let r = updated();
    r.c.hub.request_changes(REMI, 3, "maintainer");
    let diffs = r.c.hub.count(Call::Diff);
    assert_eq!(r.c.facts().reviewers["reviewer"].verdict, None);
    assert_eq!(r.c.hub.count(Call::Diff), diffs);
}

#[test]
fn a_different_base_or_edited_description_does_not_carry() {
    // Retargeted onto another base (even pointing to the same tip, and even
    // when pushed later so `since.changed()` is false) never carries.
    let r = updated();
    assert_eq!(
        r.c.facts().reviewers["reviewer"].verdict,
        Some(Verdict::Clean)
    );
    r.c.hub.set_branch(REMI, "release", &r.tip);
    r.c.hub.retarget(REMI, 3, "release");
    r.c.hub.refresh_flow(REMI, 3);
    r.c.hub.edit_flow(REMI, 3, |s| {
        s.since = Since {
            edited: None,
            retargeted: Some(200),
            pushed: Some(300),
        };
    });
    let diffs = r.c.hub.count(Call::Diff);
    let f = r.c.facts();
    assert_eq!(f.reviewers["reviewer"].verdict, None);
    assert!(!f.reviewers["reviewer"].changed);
    assert_eq!(r.c.hub.count(Call::Diff), diffs);
    assert_eq!(r.c.view(4000).stage, Stage::Review);

    // Retargeted onto a diverged base whose diff differs also refuses.
    let r = reviewed(Verdict::Clean, 100);
    let rel = r.c.hub.add(TRUNK, "rel-1");
    r.c.hub.touch("rel-1", &["docs/rel.md"]);
    r.c.hub.set_branch(REMI, "release", &rel);
    r.c.hub.retarget(REMI, 3, "release");
    r.c.hub.refresh_flow(REMI, 3);
    let now = r.c.hub.update_branch(REMI, 3, &[]);
    r.c.hub.refresh_flow(REMI, 3);
    r.c.ci("success");
    r.c.hub.flow_diff(&rel, &r.reviewed, CHANGE);
    r.c.hub.flow_diff(&rel, &now, CHANGE);
    r.c.hub.edit_flow(REMI, 3, |s| {
        s.since = Since {
            edited: None,
            retargeted: Some(200),
            pushed: Some(300),
        };
    });
    assert_eq!(r.c.facts().reviewers["reviewer"].verdict, None);
    assert_eq!(r.c.view(4000).stage, Stage::Review);

    // An edited description on record also refuses to carry.
    let r = updated();
    r.c.hub.edit_flow(REMI, 3, |s| {
        s.since = Since {
            edited: Some(200),
            retargeted: None,
            pushed: Some(300),
        };
    });
    let diffs = r.c.hub.count(Call::Diff);
    assert_eq!(r.c.facts().reviewers["reviewer"].verdict, None);
    assert_eq!(r.c.hub.count(Call::Diff), diffs);
    assert_eq!(r.c.view(4000).stage, Stage::Review);
}

#[test]
fn degraded_or_incomplete_reads_never_carry_a_clean_review() {
    let cut = CHANGE.strip_suffix(" fn c() {}\n").unwrap();
    for (why, read) in [
        ("the head's commits fail", Reading::Commits),
        ("the head's commits stop short", Reading::Commits),
        ("the reviewed head's diff fails", Reading::Diff),
        ("the head's diff fails", Reading::Diff),
        ("the reviewed head's files fail", Reading::Files),
        ("the head's diff stops short", Reading::Diff),
        ("the reviewed head's diff stops short", Reading::Diff),
        ("both diffs stop short alike", Reading::Diff),
    ] {
        let r = reviewed(Verdict::Clean, 100);
        let now = r.c.hub.update_branch(REMI, 3, &[]);
        moved_to(&r, &now, CHANGE);
        match why {
            "the head's commits fail" => r.c.hub.fail(Call::CompareCommits),
            "the head's commits stop short" => r.c.hub.short_history(&r.tip, &now, 1),
            "the reviewed head's diff fails" => r.c.hub.fail(Call::Diff.with(&r.reviewed)),
            "the head's diff fails" => r.c.hub.fail(Call::Diff.with(&now)),
            "the reviewed head's files fail" => r.c.hub.fail(Call::Files.with(&r.reviewed)),
            "the head's diff stops short" => r.c.hub.flow_diff(&r.tip, &now, cut),
            "the reviewed head's diff stops short" => r.c.hub.flow_diff(&r.tip, &r.reviewed, cut),
            _ => {
                r.c.hub.flow_diff(&r.tip, &r.reviewed, cut);
                r.c.hub.flow_diff(&r.tip, &now, cut);
            }
        }
        let f = r.c.facts();
        assert_eq!(f.reviewers["reviewer"].verdict, None, "{why}");
        let met = Degraded::Read { read };
        assert!(
            f.reads.met.iter().any(|d| d.what == met),
            "{why}: {:?}",
            f.reads
        );
        assert_eq!(r.c.view(4000).stage, Stage::Review, "{why}");
    }

    // An unparsed review mark blocks carrying without calling diff.
    const REVIEWER: &str = "review-bot[bot]";
    let mut c = Case::new();
    c.hub.remove_flow_reviews(REMI, 3);
    c.settings.review_adapter = ReviewAdapter::Conary;
    c.settings.review_authors = [crate::sim::account(REVIEWER)].into();
    let reviewed_head = c.scope().head;
    let state = serde_json::json!({
        "commit_sha": reviewed_head,
        "status": "completed",
        "has_any_findings": false,
    });
    c.hub.flow_comment(
        REMI,
        3,
        REVIEWER,
        &format!("<!-- conary-review-state:v1 {state} -->\n\nReview Summary"),
    );
    c.hub.flow_comment(
        REMI,
        3,
        REVIEWER,
        "<!-- conary-review-state:v1 {not json} -->",
    );
    let tip = c.hub.add(TRUNK, "base-1");
    c.hub.touch("base-1", &["docs/base.md"]);
    c.hub.set_branch(REMI, "main", &tip);
    let now = c.hub.update_branch(REMI, 3, &[]);
    c.hub.refresh_flow(REMI, 3);
    c.ci("success");
    c.hub.flow_diff(&tip, &reviewed_head, CHANGE);
    c.hub.flow_diff(&tip, &now, CHANGE);
    let diffs = c.hub.count(Call::Diff);
    let f = c.facts();
    assert_eq!(f.reviewers["reviewer"].verdict, None);
    assert!(
        f.reads
            .met
            .iter()
            .any(|d| d.what == Degraded::Mark { mark: Mark::Review })
    );
    assert_eq!(c.hub.count(Call::Diff), diffs);
}

#[test]
fn multiple_reviewers_and_carried_judgment_share_one_carry_check() {
    let mut r = reviewed_with(Verdict::Clean, 100, |c| {
        c.roles(&["primary", "secondary"]);
        c.settings.judge_engines = ["fixture-author".into()].into();
        c.hub.commit_details(
            &head(3),
            Some("change: fixture\n\nEngine: fixture-author\n"),
            Some("owner@example.org"),
            Some("owner@example.org"),
        );
    });
    // Also issue a passing judge verdict on the reviewed head before moving base.
    let judged = Revision::from(&r.c.hub.pull(REMI, 3).unwrap());
    let basis = Basis {
        why: vec![Trigger::AuthorEngine],
        context: r.c.context(),
    };
    r.c.judge_of(&judged, Judgment::Pass, basis);

    let now = r.c.hub.update_branch(REMI, 3, &[]);
    moved_to(&r, &now, CHANGE);

    let diffs_before = r.c.hub.count(Call::Diff);
    let files_before = r.c.hub.count(Call::Files);
    let commits_before = r.c.hub.count(Call::CompareCommits);
    let f = r.c.facts();
    assert_eq!(f.reviewers["primary"].verdict, Some(Verdict::Clean));
    assert_eq!(f.reviewers["secondary"].verdict, Some(Verdict::Clean));
    assert!(f.carried.is_some());
    // Diff read once for current head and once for earlier head (shared across
    // both reviewers and the carried judgment).
    assert_eq!(r.c.hub.count(Call::Diff) - diffs_before, 2);
    // Files read once for current head and once for earlier head.
    assert_eq!(r.c.hub.count(Call::Files) - files_before, 2);
    assert_eq!(r.c.hub.count(Call::CompareCommits) - commits_before, 1);
    assert_eq!(r.c.pass(4000).step, Step::Merge);
}

#[test]
fn shifted_hunk_carry_is_memoized_across_reviewers_and_judgment() {
    let mut r = reviewed_with(Verdict::Clean, 100, |c| {
        c.roles(&["primary", "secondary"]);
        c.settings.judge_engines = ["fixture-author".into()].into();
        c.hub.commit_details(
            &head(3),
            Some("change: fixture\n\nEngine: fixture-author\n"),
            Some("owner@example.org"),
            Some("owner@example.org"),
        );
    });
    let judged = Revision::from(&r.c.hub.pull(REMI, 3).unwrap());
    let basis = Basis {
        why: vec![Trigger::AuthorEngine],
        context: r.c.context(),
    };
    r.c.judge_of(&judged, Judgment::Pass, basis);

    r.c.hub.touch("base-1", &["src/lib.rs"]);
    let now = r.c.hub.update_branch(REMI, 3, &[]);
    moved_to(&r, &now, PR_SHIFTED);
    r.c.hub.flow_diff(&r.tip, &r.reviewed, PR_THEN);
    r.c.hub.flow_diff(TRUNK, &r.tip, BASE_ABOVE);

    let diffs_before = r.c.hub.count(Call::Diff);
    let files_before = r.c.hub.count(Call::Files);
    let merge_bases_before = r.c.hub.count(Call::MergeBase);
    let f = r.c.facts();
    assert_eq!(f.reviewers["primary"].verdict, Some(Verdict::Clean));
    assert_eq!(f.reviewers["secondary"].verdict, Some(Verdict::Clean));
    assert!(f.carried.is_some());
    // Shared Checker evaluates shifted carry once: 3 diffs (now, then, base),
    // 3 file lists (now, then, base), and 3 merge_base calls (then, now, ancestry).
    assert_eq!(r.c.hub.count(Call::Diff) - diffs_before, 3);
    assert_eq!(r.c.hub.count(Call::Files) - files_before, 3);
    assert_eq!(r.c.hub.count(Call::MergeBase) - merge_bases_before, 3);
    assert_eq!(r.c.pass(4000).step, Step::Merge);
}
