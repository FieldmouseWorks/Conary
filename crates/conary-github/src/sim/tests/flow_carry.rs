//! A judge's verdict carries to a head whose own change didn't move: the
//! judged head with only merges of its base on top, its diff from its base
//! the judged head's byte for byte ([`crate::flow::Carried`]). Anything
//! else, a degraded read included, is judged afresh.
use super::flow_case::Case;
use super::flow_judged::on;
use super::{TRUNK, head};
use crate::api::Source;
use crate::flow::*;
use crate::sim::{Call, REMI};

/// The PR's own change, as GitHub shows its diff from the merge base,
/// whichever base that is: a line added to `src/lib.rs`.
pub(super) const CHANGE: &str = "diff --git a/src/lib.rs b/src/lib.rs\n\
    index 1111111..2222222 100644\n\
    --- a/src/lib.rs\n\
    +++ b/src/lib.rs\n\
    @@ -1,2 +1,3 @@\n \
    fn a() {}\n\
    +fn b() {}\n \
    fn c() {}\n";

/// A judged PR whose head moved on.
struct Moved {
    c: Case,
    /// The revision its judgment judged.
    judged: Revision,
    /// Its base branch's tip now.
    tip: String,
}

/// PR 3, written by an engine the machine has judged, judged `verdict` on
/// its head for `why`; then its base moves on, by a change to a file of the
/// base's own. Before the PR's head moves too.
fn judged(verdict: Judgment, why: &[Trigger]) -> Moved {
    judged_with(verdict, why, |_| {})
}

/// Commit `sha` was written by the engine the machine has judged.
fn by_engine(c: &Case, sha: &str) {
    c.hub.commit_details(
        sha,
        Some("change: fixture\n\nEngine: fixture-author\n"),
        Some("owner@example.org"),
        Some("owner@example.org"),
    );
}

/// [`judged`], `prepare`d first.
fn judged_with(verdict: Judgment, why: &[Trigger], prepare: impl FnOnce(&mut Case)) -> Moved {
    let mut c = Case::new();
    prepare(&mut c);
    c.settings.judge_engines = ["fixture-author".into()].into();
    by_engine(&c, &head(3));
    assert_eq!(c.view(1).step, Step::Judge(why.to_vec()));
    let basis = on(&c, why);
    c.judge_on(verdict, basis);
    let judged = c.scope();
    let tip = c.hub.add(TRUNK, "base-1");
    c.hub.touch("base-1", &["docs/base.md"]);
    c.hub.set_branch(REMI, "main", &tip);
    Moved { c, judged, tip }
}

/// `head`, PR 3's head now, as the flow reads it: its CI green, reviewed
/// clean, and GitHub's diff of it from the base `diff`; the judged head's
/// is [`CHANGE`].
fn at(m: &Moved, head: &str, diff: &str) {
    m.c.hub.push(REMI, 3, head);
    m.c.hub.refresh_flow(REMI, 3);
    m.c.ci("success");
    m.c.hub.flow_review(REMI, 3, Verdict::Clean, 2);
    m.c.hub.flow_diff(&m.tip, &m.judged.head, CHANGE);
    m.c.hub.flow_diff(&m.tip, head, diff);
}

/// A PR judged `pass` for its author's engine, whose base GitHub then
/// merged into it: the merge its head now, its diff unchanged.
fn updated() -> Moved {
    let m = judged(Judgment::Pass, &[Trigger::AuthorEngine]);
    let now = m.c.hub.update_branch(REMI, 3, &[]);
    at(&m, &now, CHANGE);
    m
}

#[test]
fn a_merge_of_the_base_alone_keeps_the_judgment_and_asks_no_judge() {
    let mut m = updated();
    let f = m.c.facts();
    assert_ne!(f.revision, m.judged);
    assert_eq!(f.judgment, None);
    assert_eq!(f.judgment_generation, None);
    let carried = f.carried.as_ref().expect("the judgment carries");
    assert_eq!(carried.judged.revision, m.judged);
    assert_eq!(carried.judged.verdict, Judgment::Pass);
    assert_eq!(m.c.pass(3).step, Step::Merge);
    // Nothing is issued or remembered for the head now: the judgment stays
    // its own revision's.
    assert!(m.c.memory.judge_issuance.contains_key(&m.judged));
    assert!(!m.c.memory.judge_issuance.contains_key(&f.revision));
    // Merged again, as the base moves on again, it still carries.
    let tip = m.c.hub.add(&m.tip, "base-2");
    m.c.hub.touch("base-2", &["docs/more.md"]);
    m.c.hub.set_branch(REMI, "main", &tip);
    m.tip = tip;
    let again = m.c.hub.update_branch(REMI, 3, &[]);
    at(&m, &again, CHANGE);
    assert_eq!(m.c.pass(4).step, Step::Merge);
    // An owner verdict carries as itself.
    let m = judged(Judgment::Owner, &[Trigger::AuthorEngine]);
    let now = m.c.hub.update_branch(REMI, 3, &[]);
    at(&m, &now, CHANGE);
    assert_eq!(m.c.view(3).step, Step::ListOwner(Door::Judge));
}

#[test]
fn a_commit_of_the_prs_own_or_a_rebase_is_judged_afresh() {
    // Each with the judged head's diff, which an own commit that changed
    // and restored a line keeps: its commits alone refuse it.
    for why in ["a commit", "a commit, then the base merged", "a rebase"] {
        let m = judged(Judgment::Pass, &[Trigger::AuthorEngine]);
        let now = match why {
            "a commit" => m.c.hub.add(&m.judged.head, "own-1"),
            "a commit, then the base merged" => {
                let own = m.c.hub.add(&m.judged.head, "own-1");
                m.c.hub.push(REMI, 3, &own);
                m.c.hub.update_branch(REMI, 3, &[])
            }
            _ => {
                // The same commit on the base's tip, as a rebase makes it.
                let rebased = m.c.hub.change(&head(4), &m.tip, &m.judged.head);
                by_engine(&m.c, &rebased);
                rebased
            }
        };
        at(&m, &now, CHANGE);
        assert_eq!(m.c.facts().carried, None, "{why}");
        assert_eq!(
            m.c.view(3).step,
            Step::Judge(vec![Trigger::AuthorEngine]),
            "{why}"
        );
    }
}

#[test]
fn a_merge_whose_diff_differs_is_judged_afresh() {
    let edited = CHANGE.replace("+fn b() {}", "+fn b() { todo!() }");
    let moved = CHANGE.replace("@@ -1,2 +1,3 @@", "@@ -7,2 +7,3 @@");
    let base_changed = CHANGE.replace("index 1111111..", "index 3333333..");
    for (why, edits, diff) in [
        (
            "a merge that edited the PR's line",
            &["edit-1"][..],
            &edited,
        ),
        ("a merge that moved the PR's line", &["edit-1"], &moved),
        ("a base that changed the PR's file", &[], &base_changed),
    ] {
        let m = judged(Judgment::Pass, &[Trigger::AuthorEngine]);
        let now = m.c.hub.update_branch(REMI, 3, edits);
        at(&m, &now, diff);
        assert_eq!(m.c.facts().carried, None, "{why}");
        assert_eq!(
            m.c.view(3).step,
            Step::Judge(vec![Trigger::AuthorEngine]),
            "{why}"
        );
    }
}

#[test]
fn a_new_description_discussion_or_base_is_judged_afresh() {
    for why in ["description", "discussion", "base"] {
        let m = updated();
        match why {
            "description" => m.c.description("remi: other words", 5),
            "discussion" => {
                let head = m.c.scope().head;
                m.c.hub
                    .person_review(REMI, 3, "person", "User", &head, "a thought", "COMMENTED");
            }
            _ => {
                m.c.hub.set_branch(REMI, "release", &m.tip);
                m.c.hub.retarget(REMI, 3, "release");
                m.c.hub.refresh_flow(REMI, 3);
            }
        }
        assert_eq!(
            m.c.view(3).step,
            Step::Judge(vec![Trigger::AuthorEngine]),
            "{why}"
        );
    }
}

#[test]
fn an_r2_change_never_carries() {
    let why = [Trigger::R2, Trigger::AuthorEngine];
    // R2 by its files, as the decision reads them, or raised on record,
    // which the decision's read doesn't know.
    for raised in [false, true] {
        let mut m = judged_with(Judgment::Pass, &why, |c| {
            if raised {
                c.memory.raised.insert("r2".into());
            } else {
                c.hub.touch(&head(3), &["secrets/app.yaml"]);
            }
        });
        let now = m.c.hub.update_branch(REMI, 3, &[]);
        at(&m, &now, CHANGE);
        let diffs = m.c.hub.count(Call::Diff);
        assert_eq!(m.c.view(3).step, Step::Judge(why.to_vec()), "{raised}");
        // An R2 change by its files is never compared at all.
        assert_eq!(m.c.hub.count(Call::Diff) == diffs, !raised, "{raised}");
        if raised {
            // The same PR, not raised, carries: only its class refused it.
            m.c.memory.raised.clear();
            assert_eq!(m.c.view(3).step, Step::Merge);
        }
    }
}

#[test]
fn the_judged_heads_newest_word_is_what_carries() {
    let basis = |m: &Moved| on(&m.c, &[Trigger::AuthorEngine]);
    for (verdict, expected) in [
        (Judgment::Fail, Step::Judge(vec![Trigger::AuthorEngine])),
        (
            Judgment::Misdescribed,
            Step::Judge(vec![Trigger::AuthorEngine]),
        ),
        (Judgment::Owner, Step::ListOwner(Door::Judge)),
    ] {
        let mut m = updated();
        let b = basis(&m);
        let judged = m.judged.clone();
        m.c.judge_of(&judged, verdict, b);
        assert_eq!(m.c.view(3).step, expected, "{verdict:?}");
    }
}

/// The PR's last comment `gone` from what GitHub shows: edited or deleted.
fn take_back(m: &Moved, gone: &str) {
    let last = m.c.hub.comments(REMI, 3).unwrap().len() - 1;
    match gone {
        "edited" => m.c.hub.edit_flow_comment(REMI, 3, last, "edited"),
        _ => m.c.hub.delete_flow_comment(REMI, 3, last),
    }
}

#[test]
fn a_newer_word_on_the_judged_head_outlives_its_comment() {
    // A word on the judged head that may not carry, read while it's the
    // newest; its comment then edited or deleted, so GitHub shows the older
    // `pass` alone again, which still doesn't speak.
    let asked = Step::Judge(vec![Trigger::AuthorEngine]);
    for word in ["fail", "misdescribed", "tombstone"] {
        for gone in ["edited", "deleted"] {
            let mut m = updated();
            let judged = m.judged.clone();
            let b = on(&m.c, &[Trigger::AuthorEngine]);
            match word {
                "fail" => m.c.judge_of(&judged, Judgment::Fail, b),
                "misdescribed" => m.c.judge_of(&judged, Judgment::Misdescribed, b),
                _ => m.c.issue_of(&judged, |key, revision, generation| {
                    key.decision(
                        REMI,
                        3,
                        "autoland-judgment",
                        "unknown",
                        revision,
                        generation,
                    )
                }),
            }
            assert_eq!(m.c.pass(3).step, asked, "{word}");
            take_back(&m, gone);
            assert_eq!(m.c.pass(4).step, asked, "{word}, {gone}");
        }
    }
}

#[test]
fn a_newer_judgment_of_another_head_outlives_its_comment() {
    // Another head's `pass`, newer than the judged head's: the newest under
    // the base and description now, and not in the head's line, so nothing
    // carries. Its comment then edited or deleted, the judged head's older
    // `pass` still doesn't.
    let asked = Step::Judge(vec![Trigger::AuthorEngine]);
    for gone in ["edited", "deleted"] {
        let mut m = updated();
        let elsewhere = Revision {
            head: crate::sim::tree_of(&["elsewhere"]),
            ..m.judged.clone()
        };
        let b = on(&m.c, &[Trigger::AuthorEngine]);
        m.c.judge_of(&elsewhere, Judgment::Pass, b);
        assert_eq!(m.c.pass(3).step, asked);
        take_back(&m, gone);
        assert_eq!(m.c.pass(4).step, asked, "{gone}");
    }
}

#[test]
fn a_judgment_of_the_head_now_keeps_an_earlier_one_from_carrying() {
    // Judged `fail` under other words, which the PR then took back.
    let mut m = updated();
    m.c.description("remi: other words", 5);
    m.c.judge("fail");
    m.c.description("", 6);
    let diffs = m.c.hub.count(Call::Diff);
    let f = m.c.facts();
    assert!(f.judge_asked);
    assert_eq!(f.carried, None);
    // A judgment of the head now that GitHub shows keeps it from comparing.
    assert_eq!(m.c.hub.count(Call::Diff), diffs);
    let asked = Step::Judge(vec![Trigger::AuthorEngine, Trigger::Asked]);
    assert_eq!(m.c.view(3).step, asked);
    // Remembered, its comment since edited away: GitHub no longer shows
    // it, and the flow still knows a judge read the head.
    m.c.description("remi: other words", 7);
    assert_eq!(m.c.pass(4).step, Step::HandFix(Kind::JudgeFailure));
    let comments = m.c.hub.comments(REMI, 3).unwrap().len();
    m.c.hub.edit_flow_comment(REMI, 3, comments - 1, "edited");
    m.c.description("", 8);
    let f = m.c.facts();
    assert!(!f.judge_asked);
    assert!(f.carried.is_some());
    assert_eq!(m.c.view(5).step, asked);
}

#[test]
fn a_change_whose_diff_does_not_show_the_file_never_carries() {
    // Alike in both diffs, and nothing in them shows what the file holds:
    // a binary file's blobs named by abbreviated ids alone, or no blob at
    // all, so the base may have changed the file under the rename or mode.
    for (why, diff) in [
        (
            "a binary file",
            "diff --git a/src/lib.rs b/src/lib.rs\n\
             index 1111111..2222222 100644\n\
             Binary files a/src/lib.rs and b/src/lib.rs differ\n",
        ),
        (
            "a mode alone",
            "diff --git a/src/lib.rs b/src/lib.rs\nold mode 100644\nnew mode 100755\n",
        ),
        (
            "a rename alone",
            "diff --git a/src/old.rs b/src/lib.rs\nsimilarity index 100%\n\
             rename from src/old.rs\nrename to src/lib.rs\n",
        ),
    ] {
        let m = judged(Judgment::Pass, &[Trigger::AuthorEngine]);
        let now = m.c.hub.update_branch(REMI, 3, &[]);
        at(&m, &now, diff);
        m.c.hub.flow_diff(&m.tip, &m.judged.head, diff);
        let f = m.c.facts();
        assert_eq!(f.carried, None, "{why}");
        // Nothing failed to read.
        assert_eq!(f.reads.met, Vec::new(), "{why}");
        assert_eq!(
            m.c.view(3).step,
            Step::Judge(vec![Trigger::AuthorEngine]),
            "{why}"
        );
    }
}

#[test]
fn a_judgment_on_the_login_digest_speaks_only_for_its_head() {
    let mut c = Case::new();
    c.settings.judge_engines = ["fixture-author".into()].into();
    by_engine(&c, &head(3));
    let basis = Basis {
        why: vec![Trigger::AuthorEngine],
        context: Discussion::read(&c.hub, REMI, 3).unwrap().by_login().into(),
    };
    c.judge_on(Judgment::Pass, basis);
    assert_eq!(c.view(1).step, Step::Merge);
    let judged = c.scope();
    let tip = c.hub.add(TRUNK, "base-1");
    c.hub.set_branch(REMI, "main", &tip);
    let m = Moved { c, judged, tip };
    let now = m.c.hub.update_branch(REMI, 3, &[]);
    at(&m, &now, CHANGE);
    assert!(m.c.facts().carried.is_some());
    assert_eq!(m.c.view(3).step, Step::Judge(vec![Trigger::AuthorEngine]));
}

#[test]
fn ci_still_binds_the_head_now() {
    for red in [true, false] {
        let m = updated();
        if red {
            m.c.ci("failure");
        } else {
            m.c.hub.put_checks(
                &m.c.scope().head,
                serde_json::json!([{"id":1,"name":"check","status":"in_progress","conclusion":null}]),
            );
        }
        assert!(m.c.facts().carried.is_some(), "{red}");
        let step = m.c.view(3).step;
        assert!(
            !matches!(step, Step::Merge | Step::Judge(_)),
            "{red}: {step:?}"
        );
    }
}

#[test]
fn a_read_that_fails_or_stops_short_carries_nothing() {
    let cut = CHANGE.strip_suffix(" fn c() {}\n").unwrap();
    for (why, read) in [
        ("the judged head's diff fails", Reading::Diff),
        ("the head's diff fails", Reading::Diff),
        ("the judged head's files fail", Reading::Files),
        ("the head's commits stop short", Reading::Commits),
        ("the head's diff stops short", Reading::Diff),
        ("the judged head's diff stops short", Reading::Diff),
        // Equal, so only their reading whole refuses them.
        ("both diffs stop short alike", Reading::Diff),
    ] {
        let m = judged(Judgment::Pass, &[Trigger::AuthorEngine]);
        let now = m.c.hub.update_branch(REMI, 3, &[]);
        at(&m, &now, CHANGE);
        match why {
            "the judged head's diff fails" => m.c.hub.fail(Call::Diff.with(&m.judged.head)),
            "the head's diff fails" => m.c.hub.fail(Call::Diff.with(&now)),
            "the judged head's files fail" => m.c.hub.fail(Call::Files.with(&m.judged.head)),
            "the head's commits stop short" => m.c.hub.short_history(&m.tip, &now, 1),
            "the head's diff stops short" => m.c.hub.flow_diff(&m.tip, &now, cut),
            "the judged head's diff stops short" => m.c.hub.flow_diff(&m.tip, &m.judged.head, cut),
            _ => {
                m.c.hub.flow_diff(&m.tip, &m.judged.head, cut);
                m.c.hub.flow_diff(&m.tip, &now, cut);
            }
        }
        let f = m.c.facts();
        assert_eq!(f.carried, None, "{why}");
        let met = Degraded::Read { read };
        assert!(
            f.reads.met.iter().any(|d| d.what == met),
            "{why}: {:?}",
            f.reads
        );
        assert_eq!(
            m.c.view(3).step,
            Step::Judge(vec![Trigger::AuthorEngine]),
            "{why}"
        );
    }
}
