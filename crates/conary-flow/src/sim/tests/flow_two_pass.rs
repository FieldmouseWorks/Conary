//! The two-pass review shape (burrow#1695) through the real executor,
//! against the simulated GitHub: one full review, a fix round, one review
//! of that fix, at most one more fix round, and an end that never waits on
//! the owner. With `settings.review_shape` left at `rounds`, the loop is
//! the open-ended one it always was.
use super::flow_pass_case::{Case, REPO, example};
use super::flow_pass_threads::{respond, threads};
use super::head;
use crate::api::Source;
use crate::flow::{self, *};
use crate::sim::STEWARD;
use conary_core::plugin::{Answer, Finding, FindingAnswer, FixResult, Severity};
use serde_json::json;

fn two_pass() -> Case {
    let mut c = Case::new();
    c.config.settings.review_shape = ReviewShape::TwoPass;
    c.config.plugins.judge = Some(example());
    c
}

fn finding(severity: Severity, text: &str) -> Finding {
    Finding {
        path: "src/lib.rs".into(),
        line: 2,
        severity,
        text: text.into(),
    }
}

/// Passes a minute apart, each decision kept for what the run must never
/// have decided.
struct Run<'a> {
    c: &'a Case,
    now: u64,
    t: u64,
    seen: Vec<Next>,
}

impl<'a> Run<'a> {
    fn new(c: &'a Case) -> Self {
        Self {
            c,
            now: flow::jobs::now(),
            t: 0,
            seen: Vec::new(),
        }
    }
    fn at(&self) -> u64 {
        self.now + self.t
    }
    fn step(&mut self) -> Step {
        self.t += 60;
        let r = self.c.pass(self.at(), false).remove(0);
        assert_eq!(r.error, None, "{:?}", r.next);
        let next = r.next.unwrap();
        self.seen.push(next.clone());
        next.step
    }
    /// Passes until one decides a step `want` holds for.
    fn until(&mut self, want: impl Fn(&Step) -> bool) -> Step {
        for _ in 0..40 {
            let step = self.step();
            if want(&step) {
                return step;
            }
        }
        panic!("never reached it: {:?}", self.seen.last());
    }
    fn count(&self, what: impl Fn(&Step) -> bool) -> usize {
        self.seen.iter().filter(|n| what(&n.step)).count()
    }
    /// The connector's review of the head now, finding `findings`.
    fn review(&mut self, findings: &[Finding]) -> Vec<String> {
        self.t += 1;
        self.c.connector_findings(findings, self.at())
    }
    /// The fix job the flow launched answers: it pushed `to`, which lands
    /// on GitHub with its CI green, and says of each thread it was handed
    /// whether it fixed it, as `fixed` says.
    fn fix(&mut self, to: &str, fixed: impl Fn(&str) -> bool) {
        let work = self
            .c
            .record()
            .jobs
            .into_iter()
            .rev()
            .find(|w| matches!(w.purpose, flow::jobs::Purpose::Fix(_)))
            .expect("a fix job");
        let answers = work
            .handed
            .iter()
            .enumerate()
            .filter_map(|(problem, thread)| {
                let thread = thread.as_deref()?;
                Some(FindingAnswer {
                    problem,
                    fixed: fixed(thread),
                    reply: format!("Answered {thread}"),
                })
            })
            .collect();
        self.t += 1;
        respond(
            self.c,
            self.at(),
            Answer::Fix {
                result: FixResult::Pushed { head: to.into() },
                answers: Some(answers),
            },
        );
        self.c.hub.push(REPO, 3, to);
        self.c.hub.refresh_flow(REPO, 3);
        self.c.good_ci(to);
    }
    /// No owner wait, no owner listing and no stuck role in anything the
    /// run decided.
    fn waited_on_no_owner(&self) {
        for n in &self.seen {
            assert!(
                !matches!(n.step, Step::ListOwner(_) | Step::Stuck(..)),
                "{n:?}"
            );
            assert_ne!(n.stage, Stage::Owner, "{n:?}");
            assert_eq!(n.owner, None, "{n:?}");
        }
    }
}

/// The issues the flow filed, each with its comments.
fn followups(c: &Case) -> Vec<(Issue, Vec<String>)> {
    flow::Write::issues(&c.hub, REPO)
        .unwrap()
        .into_iter()
        .map(|i| {
            let comments = c
                .hub
                .comments(REPO, i.number)
                .unwrap()
                .into_iter()
                .filter_map(|c| c.body)
                .collect();
            (i, comments)
        })
        .collect()
}

/// Whether the flow listed thread `id` in the follow-up issue `url`: its
/// answer on the thread names the issue, and the thread is resolved.
fn listed(c: &Case, id: &str, url: &str) -> bool {
    let t = &threads(c)[id];
    t.resolved
        && t.comments.iter().any(|m| {
            m.author.as_ref().is_some_and(|a| a.login == STEWARD)
                && m.body.contains(url)
                && m.body.contains("follow-up issue")
        })
}

#[test]
fn a_clean_first_review_lands_after_one_pass() {
    let c = two_pass();
    c.clean_review();
    let mut run = Run::new(&c);
    assert_eq!(run.until(|s| *s == Step::Merge), Step::Merge);
    assert_eq!(run.count(|s| !matches!(s, Step::Merge)), 0);
    assert!(followups(&c).is_empty());
}

#[test]
fn findings_below_the_blocking_severity_are_listed_once_and_start_no_fix_round() {
    let c = two_pass();
    let mut run = Run::new(&c);
    let ids = run.review(&[finding(Severity::P3, "a nit")]);
    assert_eq!(run.step(), Step::FollowUp);
    // One issue, naming the PR, its one batch listing the thread; the
    // thread answered with the issue and resolved.
    let filed = followups(&c);
    assert_eq!(filed.len(), 1, "{filed:?}");
    let (issue, comments) = &filed[0];
    assert!(issue.body.as_deref().unwrap().contains("#3"));
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains(&ids[0]) && comments[0].contains("P3"));
    assert!(listed(&c, &ids[0], &issue.html_url));
    // Then the PR goes on: no fix round, no other review.
    run.until(|s| *s == Step::Merge);
    assert_eq!(
        run.count(|s| matches!(s, Step::HandFix(_) | Step::AskReview(_))),
        0
    );
    assert_eq!(run.count(|s| *s == Step::FollowUp), 1);
    assert_eq!(followups(&c).len(), 1);

    // With the shape left at rounds, the same nit starts a fix round.
    let c = Case::new();
    let mut run = Run::new(&c);
    run.review(&[finding(Severity::P3, "a nit")]);
    run.until(|s| *s == Step::HandFix(Kind::Findings));
    assert_eq!(run.count(|s| *s == Step::FollowUp), 0);
}

/// A full review with a P2, its fix, and the second review asked for:
/// what the fix-2 cases share.
fn first_pass(c: &Case) -> Run<'_> {
    let mut run = Run::new(c);
    run.review(&[finding(Severity::P2, "first review's finding")]);
    run.until(|s| *s == Step::HandFix(Kind::Findings));
    run.fix(&head(4), |_| true);
    run.until(|s| matches!(s, Step::AskReview(_)));
    run
}

#[test]
fn a_clean_review_of_the_fix_lands_with_no_judge() {
    let c = two_pass();
    let mut run = first_pass(&c);
    // The fix round was saved against the review that raised it.
    let first = c.hub.reviews(REPO, 3).unwrap().last().unwrap().id.unwrap();
    assert!(c.record().memory.fix_rounds.contains(&first));
    run.t += 1;
    c.hub.flow_review(REPO, 3, Verdict::Clean, run.at());
    run.until(|s| *s == Step::Merge);
    assert_eq!(run.count(|s| matches!(s, Step::Judge(_))), 0);
    assert_eq!(run.count(|s| matches!(s, Step::AskReview(_))), 1);
    assert!(followups(&c).is_empty());
    run.waited_on_no_owner();
}

#[test]
fn the_second_review_is_asked_for_the_fixs_own_diff() {
    const BOT: &str = "acme-reviewer[bot]";
    let mut c = two_pass();
    c.config.settings.review_adapter = ReviewAdapter::Conary;
    c.config.settings.review_authors = [crate::sim::account(BOT)].into();
    let mut run = Run::new(&c);
    // The first ask is for the full review.
    let ask = |c: &Case| {
        c.hub
            .comments(REPO, 3)
            .unwrap()
            .into_iter()
            .rev()
            .find(|m| m.user.as_ref().is_some_and(|u| u.login == STEWARD))
            .and_then(|m| m.body)
            .unwrap()
    };
    run.until(|s| matches!(s, Step::AskReview(_)));
    assert_eq!(
        ask(&c),
        "/conary review\n\n<!-- conary-review-ask:v1 {\"round\":1} -->"
    );
    // Its findings: a summary, a receipt, and a P2 thread in that review.
    let first = head(3);
    let state = json!({"commit_sha": first, "status": "completed", "has_any_findings": true});
    c.hub.flow_comment(
        REPO,
        3,
        BOT,
        &format!("<!-- conary-review-state:v1 {state} -->"),
    );
    let receipt = json!({"commit_sha": first});
    c.hub.person_review(
        REPO,
        3,
        BOT,
        "Bot",
        &first,
        &format!("<!-- conary-review-receipt:v1 {receipt} -->"),
        "COMMENTED",
    );
    let review = c.hub.reviews(REPO, 3).unwrap().last().unwrap().id;
    c.hub
        .flow_thread_at(REPO, 3, "T1", ("src/lib.rs", 2), (BOT, "[P2] fix this"));
    c.hub.edit_flow(REPO, 3, |s| {
        s.threads.get_mut("T1").unwrap().review = review;
    });
    run.until(|s| *s == Step::HandFix(Kind::Findings));
    c.run_worker();
    // The second is asked for the fix: since the commit the first read.
    run.until(|s| matches!(s, Step::AskReview(_)));
    assert_eq!(
        ask(&c),
        format!(
            "/conary review\n\n<!-- conary-review-ask:v1 {{\"round\":2,\"since\":\"{first}\"}} -->"
        )
    );
    assert_ne!(c.hub.head_of(REPO, 3), first);
}

/// The second review raises `severity`; its fix pushes head 5, answering
/// that finding as `fixed` says. Returns the run and the finding's thread.
fn second_pass(c: &Case, severity: Severity, fixed: bool) -> (Run<'_>, String) {
    let mut run = first_pass(c);
    let ids = run.review(&[finding(severity, "second review's finding")]);
    let handed = run.until(|s| *s == Step::HandFix(Kind::Findings));
    assert_eq!(handed, Step::HandFix(Kind::Findings));
    let last = run.seen.last().unwrap();
    assert!(
        last.description.starts_with("The last fix round"),
        "{}",
        last.description
    );
    run.fix(&head(5), |_| fixed);
    (run, ids[0].clone())
}

#[test]
fn a_p2_the_last_fix_round_left_goes_to_the_follow_up_and_the_pr_goes_on() {
    let c = two_pass();
    let (mut run, thread) = second_pass(&c, Severity::P2, false);
    run.until(|s| *s == Step::Merge);
    // No third review, no judge.
    assert_eq!(run.count(|s| matches!(s, Step::AskReview(_))), 1);
    assert_eq!(run.count(|s| matches!(s, Step::Judge(_))), 0);
    assert_eq!(run.count(|s| *s == Step::HandFix(Kind::Findings)), 2);
    // The finding left is filed, naming the PR, and its thread says so.
    let filed = followups(&c);
    assert_eq!(filed.len(), 1, "{filed:?}");
    let (issue, comments) = &filed[0];
    assert!(issue.body.as_deref().unwrap().contains("#3"));
    assert!(comments.iter().any(|b| b.contains(&thread)));
    assert!(listed(&c, &thread, &issue.html_url));
    run.waited_on_no_owner();
}

#[test]
fn a_p2_the_last_fix_round_fixed_files_nothing() {
    let c = two_pass();
    let (mut run, _) = second_pass(&c, Severity::P2, true);
    run.until(|s| *s == Step::Merge);
    assert_eq!(run.count(|s| matches!(s, Step::AskReview(_))), 1);
    assert_eq!(
        run.count(|s| matches!(s, Step::Judge(_) | Step::FollowUp)),
        0
    );
    assert!(followups(&c).is_empty());
}

#[test]
fn a_p1_the_second_review_raised_goes_to_the_judge_even_fixed() {
    for fixed in [true, false] {
        let c = two_pass();
        let (mut run, _) = second_pass(&c, Severity::P1, fixed);
        let judged = run.until(|s| matches!(s, Step::Judge(_)));
        assert_eq!(judged, Step::Judge(vec![Trigger::RoundLimit]), "{fixed}");
        assert_eq!(run.count(|s| matches!(s, Step::AskReview(_))), 1);
        // A P1 is never the follow-up issue's.
        assert!(followups(&c).is_empty());
        // The judge passes it, and it lands.
        c.run_worker();
        run.until(|s| *s == Step::Merge);
        run.waited_on_no_owner();
    }
}

#[test]
fn the_round_limit_never_waits_on_the_owner() {
    // With a `job` plugin, the round limit would hand the PR to the stuck
    // role, whose job can end waiting: a two-pass review's limit never does.
    for (severity, fixed) in [
        (Severity::P2, false),
        (Severity::P3, false),
        (Severity::P1, true),
        (Severity::P0, false),
    ] {
        let mut c = two_pass();
        c.config.plugins.job = Some(example());
        let (mut run, _) = second_pass_any(&c, severity, fixed);
        if severity <= Severity::P1 {
            run.until(|s| matches!(s, Step::Judge(_)));
            c.run_worker();
        }
        run.until(|s| *s == Step::Merge);
        run.waited_on_no_owner();
        assert_eq!(run.count(|s| matches!(s, Step::AskReview(_))), 1);
    }
}

/// [`second_pass`], for a second review whose finding may start no fix
/// round: a P3 is listed with no fix round, so its PR goes on at head 4.
fn second_pass_any(c: &Case, severity: Severity, fixed: bool) -> (Run<'_>, String) {
    if severity <= c.config.settings.review_blocks {
        return second_pass(c, severity, fixed);
    }
    let mut run = first_pass(c);
    let ids = run.review(&[finding(severity, "second review's nit")]);
    assert_eq!(run.step(), Step::FollowUp);
    (run, ids[0].clone())
}

#[test]
fn the_blocking_severity_is_read_only_under_the_two_pass_shape() {
    let read = |file: &str| flow::schema::load::<Config>(file.as_bytes()).map(|_| ());
    let refused = read(r#"{"settings":{"review_blocks":"p3"}}"#).unwrap_err();
    assert!(
        refused.to_string().contains("settings.review_blocks"),
        "{refused}"
    );
    read(r#"{"settings":{"review_shape":"two_pass","review_blocks":"p1"}}"#).unwrap();
    read(r#"{"settings":{"review_shape":"two_pass"}}"#).unwrap();
}

#[test]
fn a_door_gets_the_round_in_its_environment() {
    let context = ReviewContext {
        round: 2,
        since: Some(head(3)),
    };
    assert_eq!(
        context.env(),
        [
            ("CONARY_REVIEW_ROUND", "2".to_owned()),
            ("CONARY_REVIEW_SINCE", head(3)),
        ]
    );
    // A custom protocol names no ask marker: its ask is its comment alone.
    let custom = ReviewAdapter::Custom(CustomReviewAdapter {
        check_name: "acme".into(),
        ask_comment: Some("/acme review".into()),
        state_marker: "acme-state:v1".into(),
        receipt_marker: "acme-receipt:v1".into(),
    });
    assert_eq!(custom.ask(Some(&context)).unwrap(), "/acme review");
}

#[test]
fn a_push_past_the_cap_no_review_read_goes_to_the_judge() {
    // After the last fix round: its own head goes on; a person's push on
    // top of it, which no review reads, doesn't land unjudged.
    let c = two_pass();
    let (mut run, _) = second_pass(&c, Severity::P2, true);
    c.hub.push(REPO, 3, &head(6));
    c.hub.refresh_flow(REPO, 3);
    c.good_ci(&head(6));
    let judged = run.until(|s| matches!(s, Step::Judge(_) | Step::Merge));
    assert_eq!(judged, Step::Judge(vec![Trigger::RoundLimit]));
    assert_eq!(run.count(|s| matches!(s, Step::AskReview(_))), 1);
    run.waited_on_no_owner();

    // Nor after a second review that raised only a nit, which no fix
    // round followed.
    let c = two_pass();
    let (mut run, _) = second_pass_any(&c, Severity::P3, false);
    c.hub.push(REPO, 3, &head(6));
    c.hub.refresh_flow(REPO, 3);
    c.good_ci(&head(6));
    let judged = run.until(|s| matches!(s, Step::Judge(_) | Step::Merge));
    assert_eq!(judged, Step::Judge(vec![Trigger::RoundLimit]));

    // Nor a last fix round handed on a person's push no review read.
    let c = two_pass();
    let mut run = first_pass(&c);
    run.review(&[finding(Severity::P2, "second review's finding")]);
    c.hub.push(REPO, 3, &head(6));
    c.hub.refresh_flow(REPO, 3);
    c.good_ci(&head(6));
    run.until(|s| *s == Step::HandFix(Kind::Findings));
    run.fix(&head(7), |_| true);
    let judged = run.until(|s| matches!(s, Step::Judge(_) | Step::Merge));
    assert_eq!(judged, Step::Judge(vec![Trigger::RoundLimit]));
}

#[test]
fn findings_the_last_fix_round_left_open_go_to_the_follow_up_or_the_judge() {
    let c = two_pass();
    let mut run = first_pass(&c);
    let ids = run.review(&[
        finding(Severity::P1, "second review's P1"),
        finding(Severity::P2, "second review's P2"),
    ]);
    run.until(|s| *s == Step::HandFix(Kind::Findings));
    // The last fix round can't fix them: both stay open.
    run.t += 1;
    respond(
        &c,
        run.at(),
        Answer::Fix {
            result: FixResult::Unable {
                why: "can't".into(),
            },
            answers: None,
        },
    );
    run.until(|s| *s == Step::FollowUp);
    let (issue, _) = &followups(&c)[0];
    assert!(listed(&c, &ids[1], &issue.html_url));
    assert!(!threads(&c)[&ids[0]].resolved);
    run.until(|s| *s == Step::Concede);
    assert!(threads(&c)[&ids[0]].resolved);
    let judged = run.until(|s| matches!(s, Step::Judge(_)));
    assert_eq!(judged, Step::Judge(vec![Trigger::RoundLimit]));
    // No third fix round, no third review.
    assert_eq!(run.count(|s| *s == Step::HandFix(Kind::Findings)), 2);
    assert_eq!(run.count(|s| matches!(s, Step::AskReview(_))), 1);
    run.waited_on_no_owner();
}

#[test]
fn a_nit_beside_a_blocking_finding_is_listed_before_the_fix_is_handed_the_rest() {
    let c = two_pass();
    let mut run = Run::new(&c);
    let ids = run.review(&[
        finding(Severity::P2, "a finding"),
        finding(Severity::P3, "a nit"),
    ]);
    assert_eq!(run.step(), Step::FollowUp);
    run.until(|s| *s == Step::HandFix(Kind::Findings));
    let work = c
        .record()
        .jobs
        .into_iter()
        .rev()
        .find(|w| matches!(w.purpose, flow::jobs::Purpose::Fix(_)))
        .unwrap();
    let handed: Vec<_> = work.handed.into_iter().flatten().collect();
    assert_eq!(handed, [ids[0].clone()]);
}

#[test]
fn a_nit_anyone_but_the_reviewer_opened_still_blocks() {
    let c = two_pass();
    c.clean_review();
    c.hub.flow_thread_at(
        REPO,
        3,
        "T1",
        ("src/lib.rs", 2),
        ("someone", "![P3 Badge] a person's nit"),
    );
    let mut run = Run::new(&c);
    run.until(|s| *s == Step::HandFix(Kind::Findings));
    assert_eq!(run.count(|s| *s == Step::FollowUp), 0);
}

#[test]
fn enabling_two_pass_on_open_pr_with_prior_rounds_asks_for_first_two_pass_review() {
    const BOT: &str = "acme-reviewer[bot]";
    let mut c = Case::new();
    c.config.settings.review_adapter = ReviewAdapter::Conary;
    c.config.settings.review_authors = [crate::sim::account(BOT)].into();
    c.config.plugins.judge = Some(example());
    let ask = |c: &Case| {
        c.hub
            .comments(REPO, 3)
            .unwrap()
            .into_iter()
            .rev()
            .find(|m| m.user.as_ref().is_some_and(|u| u.login == STEWARD))
            .and_then(|m| m.body)
            .unwrap()
    };
    let post_conary_findings = |c: &Case, thread: &str, commit: &str, body: &str| {
        let state = json!({"commit_sha": commit, "status": "completed", "has_any_findings": true});
        c.hub.flow_comment(
            REPO,
            3,
            BOT,
            &format!("<!-- conary-review-state:v1 {state} -->"),
        );
        let receipt = json!({"commit_sha": commit});
        c.hub.person_review(
            REPO,
            3,
            BOT,
            "Bot",
            commit,
            &format!("<!-- conary-review-receipt:v1 {receipt} -->"),
            "COMMENTED",
        );
        let review = c.hub.reviews(REPO, 3).unwrap().last().unwrap().id;
        c.hub
            .flow_thread_at(REPO, 3, thread, ("src/lib.rs", 2), (BOT, body));
        c.hub.edit_flow(REPO, 3, |s| {
            s.threads.get_mut(thread).unwrap().review = review;
        });
    };

    let mut run = Run::new(&c);
    // Two review-and-fix rounds under `rounds` before enabling `two_pass`.
    run.until(|s| matches!(s, Step::AskReview(_)));
    post_conary_findings(&c, "T_pre1", &head(3), "[P2] prior finding 1");
    run.until(|s| *s == Step::HandFix(Kind::Findings));
    run.fix(&head(4), |_| true);

    run.until(|s| matches!(s, Step::AskReview(_)));
    post_conary_findings(&c, "T_pre2", &head(4), "[P2] prior finding 2");
    run.until(|s| *s == Step::HandFix(Kind::Findings));
    run.fix(&head(5), |_| true);
    run.until(|s| matches!(s, Step::PostFix(_)));
    let (saved_now, saved_t) = (run.now, run.t);
    drop(run);

    c.config.settings.review_shape = ReviewShape::TwoPass;
    let mut run = Run {
        c: &c,
        now: saved_now,
        t: saved_t,
        seen: Vec::new(),
    };
    // Enabling two-pass on an already-reviewed PR must not immediately hit the
    // two-pass cap on unread head(5); it asks for round 1 with no `since`.
    let next = run.until(|s| !matches!(s, Step::Wait { .. }));
    assert!(matches!(next, Step::AskReview(_)), "{next:?}");
    assert_eq!(
        ask(&c),
        "/conary review\n\n<!-- conary-review-ask:v1 {\"round\":1} -->"
    );
    assert_eq!(
        c.record()
            .memory
            .two_pass_baseline
            .as_ref()
            .map(|b| (b.rounds, b.raised.len())),
        Some((2, 2))
    );

    // Its first two-pass review raises a P2; after fixing to head(6), the
    // second ask ignores the baselined rounds and sets `since` to head(5).
    let p1 = head(5);
    post_conary_findings(&c, "T_tp1", &p1, "[P2] two-pass finding 1");
    run.until(|s| *s == Step::HandFix(Kind::Findings));
    run.fix(&head(6), |_| true);
    let next = run.until(|s| matches!(s, Step::AskReview(_) | Step::Judge(_)));
    assert!(matches!(next, Step::AskReview(_)), "{next:?}");
    assert_eq!(
        ask(&c),
        format!(
            "/conary review\n\n<!-- conary-review-ask:v1 {{\"round\":2,\"since\":\"{p1}\"}} -->"
        )
    );
    // A clean second pass merges without hitting the judge.
    let p2 = head(6);
    let state = json!({"commit_sha": p2, "status": "completed", "has_any_findings": false});
    c.hub.flow_comment(
        REPO,
        3,
        BOT,
        &format!("<!-- conary-review-state:v1 {state} -->"),
    );
    let receipt = json!({"commit_sha": p2});
    c.hub.person_review(
        REPO,
        3,
        BOT,
        "Bot",
        &p2,
        &format!("<!-- conary-review-receipt:v1 {receipt} -->"),
        "APPROVED",
    );
    run.until(|s| *s == Step::Merge);
    assert_eq!(run.count(|s| matches!(s, Step::Judge(_))), 0);
}

#[test]
fn fresh_memory_two_pass_baselines_prior_head_rounds() {
    // Subcase A: unread current head with two resolved prior-head finding rounds
    // and no persisted flow memory yet.
    let c = two_pass();
    let t1 = c.connector_findings(&[finding(Severity::P2, "old finding 1")], 10);
    c.hub.edit_flow(REPO, 3, |s| {
        s.threads.get_mut(&t1[0]).unwrap().resolved = true;
        s.open_threads -= 1;
    });
    c.hub.push(REPO, 3, &head(4));
    c.hub.refresh_flow(REPO, 3);
    c.good_ci(&head(4));

    let t2 = c.connector_findings(&[finding(Severity::P2, "old finding 2")], 20);
    c.hub.edit_flow(REPO, 3, |s| {
        s.threads.get_mut(&t2[0]).unwrap().resolved = true;
        s.open_threads -= 1;
    });
    c.hub.push(REPO, 3, &head(5));
    c.hub.refresh_flow(REPO, 3);
    c.good_ci(&head(5));

    let mut run = Run::new(&c);
    let next = run.until(|s| !matches!(s, Step::Wait { .. }));
    assert!(matches!(next, Step::AskReview(_)), "{next:?}");
    assert_eq!(
        c.record()
            .memory
            .two_pass_baseline
            .as_ref()
            .map(|b| (b.rounds, b.raised.len())),
        Some((2, 2))
    );

    // Two-pass pass 1 on head(5) gets a full fix -> pass 2 -> clean -> merge.
    run.review(&[finding(Severity::P2, "pass 1 finding")]);
    run.until(|s| *s == Step::HandFix(Kind::Findings));
    run.fix(&head(6), |_| true);
    let next = run.until(|s| matches!(s, Step::AskReview(_) | Step::Judge(_)));
    assert!(matches!(next, Step::AskReview(_)), "{next:?}");
    run.t += 1;
    c.hub.flow_review(REPO, 3, Verdict::Clean, run.at());
    run.until(|s| *s == Step::Merge);
    assert_eq!(run.count(|s| matches!(s, Step::Judge(_))), 0);

    // Subcase B: fresh memory with one resolved prior-head finding round and
    // unresolved findings already present on the current head.
    let c2 = two_pass();
    let old = c2.connector_findings(&[finding(Severity::P2, "old finding")], 10);
    c2.hub.edit_flow(REPO, 3, |s| {
        s.threads.get_mut(&old[0]).unwrap().resolved = true;
        s.open_threads -= 1;
    });
    c2.hub.push(REPO, 3, &head(4));
    c2.hub.refresh_flow(REPO, 3);
    c2.good_ci(&head(4));
    c2.connector_findings(&[finding(Severity::P2, "current head finding")], 20);

    let mut run2 = Run::new(&c2);
    let handed = run2.until(|s| *s == Step::HandFix(Kind::Findings));
    assert_eq!(handed, Step::HandFix(Kind::Findings));
    assert!(
        !run2
            .seen
            .last()
            .unwrap()
            .description
            .starts_with("The last fix round"),
        "{:?}",
        run2.seen.last()
    );
    assert_eq!(
        c2.record()
            .memory
            .two_pass_baseline
            .as_ref()
            .map(|b| (b.rounds, b.raised.len())),
        Some((1, 1))
    );
    run2.fix(&head(5), |_| true);
    let next = run2.until(|s| matches!(s, Step::AskReview(_) | Step::Judge(_)));
    assert!(matches!(next, Step::AskReview(_)), "{next:?}");
    run2.t += 1;
    c2.hub.flow_review(REPO, 3, Verdict::Clean, run2.at());
    run2.until(|s| *s == Step::Merge);
    assert_eq!(run2.count(|s| matches!(s, Step::Judge(_))), 0);
}
