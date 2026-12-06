//! A judgment's discussion digest across renames. The id digest, which the
//! flow asks a judge on, names each author by account id: renaming an
//! account or an App that took part asks for no new judgment. The login
//! digest is what a judgment asked before it was asked on: it still speaks
//! for its own head while the discussion and its logins are unchanged, and a
//! new head is judged on the id digest.
use super::flow_case::Case;
use super::flow_judged::{answer, capped, on};
use crate::api::Source;
use crate::flow::*;
use crate::sim::{CONNECTOR, REMI, STEWARD};

/// The discussion as GitHub shows it now.
fn now(c: &Case) -> Discussion {
    Discussion::read(&c.hub, REMI, 3).unwrap()
}

/// Judged for `why` on the discussion now, as a judgment asked before the
/// id digest was: on its login digest.
fn on_login(c: &Case, why: &[Trigger]) -> Basis {
    Basis {
        why: why.to_vec(),
        context: now(c).by_login().into(),
    }
}

/// A capped case whose discussion has every kind of author in both places a
/// judge reads: the reviewer's App on a thread and in its review bodies,
/// the steward's App answering on the thread, and a person on a thread of
/// their own and in a review body.
fn discussed() -> Case {
    let c = capped();
    answer(&c, "fix-1");
    c.hub
        .flow_thread_comments(REMI, 3, "T1", &[("person", "a finding")]);
    c.hub.flow_thread(REMI, 3, "T1", true);
    let head = c.scope().head;
    c.hub
        .person_review(REMI, 3, "person", "User", &head, "another", "COMMENTED");
    let shown = now(&c);
    for (thread, author) in [("T0", CONNECTOR), ("T0", STEWARD), ("T1", "person")] {
        let comments = &c.hub.snapshot(REMI, 3).unwrap().threads[thread].comments;
        assert!(
            comments
                .iter()
                .any(|m| m.author.as_ref().unwrap().login == author),
            "{thread} {author}"
        );
    }
    let reviews = review_bodies(&c.hub.reviews(REMI, 3).unwrap());
    for author in [CONNECTOR, "person"] {
        assert!(
            reviews
                .values()
                .any(|r| r.author.as_ref().unwrap().login == author),
            "{author}"
        );
    }
    assert_eq!(shown, now(&c));
    c
}

#[test]
fn a_judgment_on_the_id_digest_still_counts_when_an_account_in_its_discussion_is_renamed() {
    for (verdict, expected) in [
        (Judgment::Pass, Step::Merge),
        (Judgment::Owner, Step::ListOwner(Door::Judge)),
    ] {
        let mut c = discussed();
        let basis = on(&c, &[Trigger::Asked, Trigger::RoundLimit]);
        c.judge_on(verdict, basis);
        assert_eq!(c.view(4001).step, expected);
        let judged = now(&c);
        for (at, (from, to)) in [
            (4002, (CONNECTOR, "renamed-reviewer[bot]")),
            (4003, (STEWARD, "renamed-steward[bot]")),
            (4004, ("person", "renamed-person")),
        ] {
            let before = now(&c);
            c.hub.rename(from, to);
            // GitHub shows the new login: the login digest sees another
            // discussion, the id digest the same one.
            let after = now(&c);
            assert_ne!(after.by_login(), before.by_login(), "{from}");
            assert_eq!(after.context(), judged.context(), "{from}");
            assert_eq!(c.view(at).step, expected, "{from}");
        }
    }
}

#[test]
fn a_judgment_asked_on_the_login_digest_counts_for_its_head_until_the_head_moves() {
    for (verdict, expected) in [
        (Judgment::Pass, Step::Merge),
        (Judgment::Owner, Step::ListOwner(Door::Judge)),
    ] {
        let mut c = discussed();
        let basis = on_login(&c, &[Trigger::Asked, Trigger::RoundLimit]);
        assert_ne!(basis.context, now(&c).context());
        c.judge_on(verdict, basis);
        assert_eq!(c.view(4001).step, expected);
        // Resolving or reopening a thread adds nothing a judge hasn't read,
        // in either digest (open, it goes to a fix, judged or not).
        let judged = now(&c);
        c.hub.flow_thread(REMI, 3, "T1", false);
        assert_eq!(now(&c), judged);
        c.hub.flow_thread(REMI, 3, "T1", true);
        assert_eq!(c.view(4003).step, expected);
        // The head moves: the judgment speaks for its own revision alone.
        let judged = c.scope();
        c.push(&super::head(4));
        c.secret();
        c.review("primary", Verdict::Clean, 4100);
        let f = c.facts();
        assert_ne!(f.revision, judged);
        assert_eq!(f.judgment, None);
        assert_eq!(c.view(4101).step, Step::Judge(vec![Trigger::R2]));
        // A judgment on the new head counts on the id digest.
        let basis = on(&c, &[Trigger::R2]);
        c.judge_on(verdict, basis);
        assert_eq!(c.view(4102).step, expected);
    }
}

#[test]
fn a_judgment_asked_on_the_login_digest_asks_again_when_its_discussion_changes() {
    type Change = fn(&Case);
    let changes: [(&str, Change); 5] = [
        ("an answer", |c| answer(c, "fix-2")),
        ("an edited finding", |c| {
            c.hub
                .flow_thread_comments(REMI, 3, "T1", &[("person", "an edited finding")]);
        }),
        ("a new thread", |c| {
            c.hub
                .flow_thread_comments(REMI, 3, "T2", &[("person", "a new finding")]);
        }),
        ("an edited review body", |c| {
            let id = c.hub.reviews(REMI, 3).unwrap().last().unwrap().id.unwrap();
            c.hub.edit_review_body(REMI, 3, id, "another, answered");
        }),
        // A rename changes the login digest: the cost the id digest
        // removes, for judgments asked before it.
        ("a rename", |c| {
            c.hub.rename(STEWARD, "renamed-steward[bot]")
        }),
    ];
    for (what, change) in changes {
        let mut c = discussed();
        let basis = on_login(&c, &[Trigger::Asked, Trigger::RoundLimit]);
        c.judge_on(Judgment::Pass, basis);
        assert_eq!(c.view(4001).step, Step::Merge, "{what}");
        let judged = c.facts();
        change(&c);
        assert_eq!(
            c.view(4002).step,
            Step::Judge(vec![Trigger::Asked, Trigger::RoundLimit]),
            "{what}"
        );
        // The old issuance stays. It only no longer speaks.
        assert_eq!(c.facts().judgment, judged.judgment, "{what}");
        // A judgment asked now is on the id digest, and counts.
        assert_ne!(now(&c).context(), now(&c).by_login(), "{what}");
        let basis = on(&c, &[Trigger::Asked, Trigger::RoundLimit]);
        c.judge_on(Judgment::Pass, basis);
        assert_eq!(c.view(4003).step, Step::Merge, "{what}");
    }
}
