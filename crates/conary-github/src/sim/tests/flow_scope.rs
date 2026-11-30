use super::flow_case::Case;
use crate::flow::*;
use crate::sim::REMI;
use serde_json::json;
#[test]
fn a_judge_already_asked_for_still_decides_when_ci_appears_or_description_changes() {
    // handle.py:800 / 849: ordinary CI does not pass a judge already asked on this head and base.
    let mut c = Case::new();
    c.no_ci();
    c.pass(0);
    assert_eq!(c.pass(700).step, Step::Judge(vec![Trigger::NoCi]));
    c.jobs.insert(
        Kind::Judge,
        Job {
            id: "judge".into(),
            revision: c.scope(),
            state: JobState::Queued,
            started: 700,
            repeated: false,
        },
    );
    c.ci("success");
    assert!(matches!(c.pass(800).step, Step::Wait { .. }));
    c.description("its new description", 850);
    c.review("reviewer", Verdict::Clean, 851);
    // Only the judge already started holds now: the request carries its reasons.
    assert_eq!(c.pass(900).step, Step::Judge(vec![]));
}
#[test]
fn an_older_landers_v1_judgment_marker_counts_for_nothing() {
    // The older lander's v1 seal named no generation and no basis, and
    // nothing writes one any more. One left on a PR, sealed with the
    // machine's judge key by a trusted verdict author, is no pass, no block
    // and no judge request.
    for verdict in ["land", "failed", "owner", "pass", "fail"] {
        for on in ["main".to_string(), format!("main {}", fingerprint(""))] {
            let why = format!("{verdict} on {on}");
            let mut c = Case::new();
            let key = SealKey::from_hex(&"a".repeat(64)).unwrap();
            c.settings.judge_key = Some(key.clone());
            c.settings
                .verdict_authors
                .insert(crate::sim::account("owner"));
            let scope = c.scope();
            let tag = key.seal(REMI, 3, "autoland-judgment", verdict, &scope.head, &on);
            c.hub.flow_comment(
                REMI,
                3,
                "owner",
                &format!("<!-- autoland-judgment: {verdict} {} {tag} -->", scope.head),
            );
            let f = c.facts();
            assert_eq!(f.judgment, None, "{why}");
            assert_eq!(f.judgment_generation, None, "{why}");
            assert!(!f.judge_asked, "{why}");
            assert_eq!(c.view(900).step, Step::Merge, "{why}");
            // Where the flow owes a judgment for a reason of its own, the
            // marker passes nothing and asks for nothing more.
            c.hub.commit_details(
                &scope.head,
                Some("change: code\n\nEngine: codex\n"),
                Some("author@example.org"),
                Some("author@example.org"),
            );
            assert_eq!(
                c.view(900).step,
                Step::Judge(vec![Trigger::AuthorEngine]),
                "{why}"
            );
        }
    }
}
#[test]
fn owner_label_holds_before_red_pending_ci_or_threads() {
    // handle.py:679: needs-owner takes precedence over every ordinary fix/review path.
    for scenario in 0..3 {
        let c = Case::new();
        c.label(&["needs-peter"]);
        match scenario {
            0 => c.ci("failure"),
            1 => c.hub.put_checks(
                &c.scope().head,
                json!([{"id":1,"name":"ci","status":"in_progress","conclusion":null}]),
            ),
            _ => c.threads(1),
        }
        assert_eq!(c.view(7200).step, Step::ListOwner(Door::Label));
    }
}
#[test]
fn documentation_policy_waives_only_the_review_round_not_findings_or_ci() {
    // handle.py:526 / 533 / 571: docs-only can land, mixed/policy code must be reviewed.
    for (paths, review) in [
        (&["docs/a.md", "README.md"][..], false),
        (&["docs/a.md", "src/a.rs"][..], true),
        (&["docs/AGENTS.md"][..], true),
        (&["docs/DESIGN.md"][..], true),
    ] {
        let mut c = Case::new();
        c.roles(&["reviewer"]);
        c.hub.touch(&c.scope().head, paths);
        assert_eq!(
            c.view(200).step,
            if review {
                Step::Wait { until: Some(QUIET) }
            } else {
                Step::Merge
            }
        );
    }
    for red in [false, true] {
        let mut c = Case::new();
        c.roles(&["reviewer"]);
        c.hub.touch(&c.scope().head, &["docs/a.md"]);
        if red {
            c.ci("failure");
        } else {
            c.threads(1);
        }
        assert_eq!(
            c.view(7200).step,
            Step::HandFix(if red { Kind::Red } else { Kind::Findings })
        );
    }
}
#[test]
fn ordinary_workflow_changes_are_reviewed_and_land_without_an_r2_gate() {
    // handle.py:370 / gates.py:9: .github alone is ordinary code; one-way paths come from policy.
    let c = Case::new();
    c.hub
        .touch(&c.scope().head, &[".github/workflows/ci.yml", "src/app.rs"]);
    assert_eq!(c.view(700).step, Step::Merge);
}
#[test]
fn a_cut_file_list_requires_judgment_and_cannot_keep_a_bots_ci_exemption() {
    // handle.py:507 / gates.py:97: paths beyond the readable list may hide an R2 or gate edit.
    let c = Case::new();
    let names: Vec<_> = (0..300).map(|i| format!("src/{i}.rs")).collect();
    let refs: Vec<_> = names.iter().map(String::as_str).collect();
    c.hub.touch(&c.scope().head, &refs);
    assert_eq!(c.facts().classified.class, conary_core::Class::R2);
    assert_eq!(c.view(700).step, Step::Judge(vec![Trigger::R2]));
}
#[test]
fn build_recipe_wins_when_case_variants_name_the_same_check() {
    // proving.py:550: a check configured as both job and build belongs to the build alone.
    let mut c = Case::new();
    c.settings
        .proofs
        .insert("VM".into(), Recipe::Job("run it".into()));
    c.settings
        .proofs
        .insert("vm".into(), Recipe::Build("checks.vm".into()));
    assert_eq!(c.settings.machine().len(), 1);
    assert!(
        matches!(c.view(700).proof,Some(ProofPlan::Prepare(ref checks)) if checks.len()==1 && matches!(checks["vm"],Recipe::Build(_)))
    );
}

#[test]
fn confirmed_label_application_cannot_replace_person_approval() {
    // Even a persisted legacy label observation cannot authorize the revision.
    let mut c = Case::new();
    c.judge("owner");
    assert_eq!(c.pass(700).step, Step::ListOwner(Door::Judge));
    let mut legacy = serde_json::to_value(&c.memory).unwrap();
    legacy["owner_saw"] = serde_json::json!(c.scope());
    c.memory = serde_json::from_value(legacy).unwrap();
    assert_eq!(c.pass(709).step, Step::ListOwner(Door::Judge));
    c.approve();
    assert_eq!(c.pass(710).step, Step::Merge);
    c.push("new-head-after-persons-answer");
    c.review("reviewer", Verdict::Clean, 720);
    c.judge("owner");
    assert_eq!(c.view(900).step, Step::ListOwner(Door::Judge));
}
#[test]
fn the_newest_sealed_judge_verdict_for_the_revision_wins() {
    // handle.py:486: land after owner on this head supersedes it, but owner after land holds again.
    let mut c = Case::new();
    c.judge("owner");
    assert_eq!(c.pass(700).step, Step::ListOwner(Door::Judge));
    c.judge("pass");
    assert_eq!(c.pass(800).step, Step::Merge);
    c.judge("owner");
    assert_eq!(c.pass(900).step, Step::ListOwner(Door::Judge));
}
#[test]
fn missing_proof_statuses_still_run_even_without_other_ci_or_on_a_dependency() {
    // handle.py:789 / 917: absent is pending for configured machine checks, never a no-CI judge.
    for (ci, bot) in [(true, false), (false, false), (true, true)] {
        let mut c = Case::new();
        c.settings
            .proofs
            .insert("proof".into(), Recipe::Run(vec!["run proof".into()]));
        if !ci {
            c.no_ci();
        }
        if bot {
            c.hub
                .edit_pull(REMI, 3, |p| p["head"]["ref"] = json!("dependabot/pkg-2"));
            c.hub.refresh_flow(REMI, 3);
        }
        assert_eq!(c.view(900).step, Step::Prepare);
        c.ready(true);
        assert_eq!(c.view(900).step, Step::Prove);
        assert!(matches!(c.view(900).proof, Some(ProofPlan::Prove { .. })));
    }
}
#[test]
fn failed_proofs_get_their_own_fix_after_the_findings_job_ends() {
    // handle.py:862 / 872 / 907: a red proof is a new fix kind, serialized behind a findings job.
    for bot in [false, true] {
        let mut c = Case::new();
        c.settings
            .proofs
            .insert("proof".into(), Recipe::Job("run proof".into()));
        if bot {
            c.hub
                .edit_pull(REMI, 3, |p| p["head"]["ref"] = json!("dependabot/pkg-2"));
            c.hub.refresh_flow(REMI, 3);
        }
        c.produce("proof", Some("failure"));
        c.jobs.insert(
            Kind::Findings,
            Job {
                id: "findings".into(),
                revision: c.scope(),
                state: JobState::Running,
                started: 700,
                repeated: false,
            },
        );
        assert!(matches!(c.pass(7200).step, Step::Wait { .. }));
        c.jobs.get_mut(&Kind::Findings).unwrap().state = JobState::Done;
        assert_eq!(c.pass(7300).step, Step::HandFix(Kind::Red));
    }
}
#[test]
fn a_major_renovate_proof_waits_for_its_sweeps_verdict() {
    // handle.py:922: no second proof job beside renovate-sweep before its ok.
    let mut c = Case::new();
    c.settings
        .proofs
        .insert("proof".into(), Recipe::Run(vec!["run proof".into()]));
    c.programs();
    c.hub.edit_pull(REMI, 3, |p| {
        p["head"]["ref"] = json!("renovate/pkg-2");
        p["title"] = json!("Update pkg from 1.4 to 2.0");
    });
    c.hub.refresh_flow(REMI, 3);
    assert!(matches!(c.view(900).step, Step::Wait { .. }));
    c.sweep("ok");
    c.review("reviewer", Verdict::Clean, 950);
    assert_eq!(c.view(1000).step, Step::Prove);
}
#[test]
fn a_red_check_past_the_first_page_of_suites_is_read() {
    // handle.py:978: something beyond the first check page could be red, and
    // the suites are read to the end to see it.
    let c = Case::new();
    let head = c.scope().head;
    for i in 0..crate::api::PER_PAGE {
        c.hub
            .check_run(&head, &format!("shard {i}"), "success", None);
    }
    c.hub.check_run(&head, "last", "failure", None);
    let n = c.view(7200);
    assert_eq!(n.step, Step::HandFix(Kind::Red), "{}", n.description);
}
#[test]
fn red_negative_and_other_named_checks_request_the_same_ci_fix_kind() {
    // handle.py:890: the negative's explanatory brief is executor formatting; its decision is a red-CI fix.
    for name in ["check / negative", "negative", "check / non-negative", "ci"] {
        let c = Case::new();
        c.hub.ci(&c.scope().head, &[(name, "failure")]);
        assert_eq!(c.view(7200).step, Step::HandFix(Kind::Red));
    }
}

#[test]
fn stacked_prs_wait_through_findings_red_ci_and_age_then_review_after_retarget() {
    // stacked.py:12 / 24 / 32: none of these facts starts work until the PR is retargeted; release branches are ordinary bases.
    for scenario in 0..4 {
        let mut c = Case::new();
        c.roles(&["reviewer"]);
        c.hub.pr(REMI, 2, &super::head(2));
        c.hub
            .edit_pull(REMI, 2, |p| p["head"]["ref"] = json!("below"));
        c.hub.set_branch(REMI, "below", super::TRUNK);
        c.hub.retarget(REMI, 3, "below");
        c.hub.refresh_flow(REMI, 3);
        match scenario {
            0 => c.review("reviewer", Verdict::Clean, 600),
            1 => {}
            2 => c.threads(1),
            _ => c.ci("failure"),
        }
        for at in [0, 700, 2 * 86400] {
            let n = c.pass(at);
            assert_eq!(n.stage, Stage::Base);
            assert!(matches!(n.step, Step::Wait { .. }));
            assert_eq!(n.overdue_at, None);
            assert_eq!(n.owner_notice, None);
        }
        c.hub.retarget(REMI, 3, "main");
        c.hub.refresh_flow(REMI, 3);
        // GitHub dates the retarget after the head's push.
        c.hub
            .edit_flow(REMI, 3, |s| s.since.retargeted = Some(2 * 86400));
        c.threads(0);
        c.ci("success");
        let retargeted = c.pass(2 * 86400 + 1).step;
        if scenario == 0 {
            // Its clean review read the diff against the base below.
            assert_eq!(retargeted, Step::Judge(vec![Trigger::Changed]));
        } else {
            assert!(matches!(retargeted, Step::AskReview(_)));
        }
        c.review("reviewer", Verdict::Clean, 2 * 86400 + 2);
        assert_eq!(
            c.pass(2 * 86400 + 3).step,
            Step::Judge(vec![Trigger::Changed])
        );
        c.judge("pass");
        assert_eq!(c.pass(2 * 86400 + 4).step, Step::Merge);
        c.hub.set_branch(REMI, "release/1.x", super::TRUNK);
        c.hub.retarget(REMI, 3, "release/1.x");
        c.hub.refresh_flow(REMI, 3);
        c.hub
            .edit_flow(REMI, 3, |s| s.since.retargeted = Some(2 * 86400 + 5));
        // A release branch is an ordinary base, not a PR below: the new
        // base is judged, not waited on.
        assert_eq!(
            c.view(2 * 86400 + 6).step,
            Step::Judge(vec![Trigger::Changed])
        );
        c.judge("pass");
        assert_eq!(c.view(2 * 86400 + 6).step, Step::Merge);
    }
}

#[test]
fn only_the_connectors_rest_login_can_supply_a_review() {
    // review_step.py: a person with the App's GraphQL name is not its REST [bot] identity.
    for (who, accepted) in [
        (crate::sim::CONNECTOR, true),
        ("mallory", false),
        ("chatgpt-codex-connector", false),
    ] {
        let mut c = Case::new();
        c.roles(&["reviewer"]);
        let scope = c.scope();
        let state = json!({"code_review":{"commit_sha":scope.head,"has_any_findings":false,"status":"completed"}});
        c.hub.flow_comment(
            REMI,
            3,
            who,
            &format!("<!-- codex-review-state:v1 {state} -->"),
        );
        assert_eq!(
            c.view(200).step,
            if accepted {
                Step::Merge
            } else {
                Step::Wait { until: Some(QUIET) }
            },
            "{who}"
        );
    }
}
#[test]
fn a_review_with_an_invalid_time_stops_the_reader() {
    // reviews.rs: a malformed review time is an error, never clean coverage.
    let c = Case::new();
    let head = c.scope().head;
    let body = format!("**Reviewed commit:** `{}`", &head[..10]);
    c.hub.put_reviews(REMI,3,json!([{"id":1,"user":{"login":crate::sim::CONNECTOR, "id": crate::sim::id(crate::sim::CONNECTOR),"type":"Bot"},"body":body,"commit_id":head,"state":"COMMENTED","submitted_at":"yesterday"}]));
    assert!(
        read(
            &c.hub,
            &REMI.parse().unwrap(),
            3,
            &conary_core::Policy::parse(b"{}").unwrap(),
            c.settings.clone(),
            &[crate::sim::account("owner")].into()
        )
        .is_err()
    );
}
#[test]
fn reader_keeps_the_description_it_bound_for_the_future_executor() {
    // handle.py:449 / review.py:277: a task must receive exactly the PR text read, never a later refetch.
    let c = Case::new();
    c.description("The exact text whose verdict will be sealed.", 700);
    let f = c.facts();
    assert_eq!(
        f.description,
        "The exact text whose verdict will be sealed."
    );
    assert_eq!(f.number, 3);
    assert_eq!(f.repo.to_string(), REMI);
    c.description("A later edit", 701);
    assert_ne!(c.facts().description, f.description);
}
