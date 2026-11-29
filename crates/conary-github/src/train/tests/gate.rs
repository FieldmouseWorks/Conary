//! The gate: what its checks' runs say about a candidate, and the
//! attestations a required check's pass counts only with, its job's own, on
//! the candidate's commit and tree, signed by the shared CI the machine
//! names at a commit on its repo's main.

use super::*;
use crate::attest::ARTIFACT;
use conary_core::op::Attest;

#[test]
fn the_gates_results_are_recorded_for_the_candidates_commit_alone() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = store(&dir);
    let hub = github(&[3]);
    join_all(&mut store, &hub, &[3]);
    let (id, _) = gating(&step_once(&mut store, &hub));
    let commit = store.ledger().candidate(id).unwrap().commit.to_string();
    hub.put_checks(&commit.clone(),
        json!([
            {"id": 2, "name": "check / check", "app": {"slug": "github-actions"}, "status": "completed", "conclusion": "success",
             "html_url": "https://github.com/FieldmouseWorks/remi/actions/runs/1/job/1"},
            {"id": 3, "name": "slow", "status": "in_progress", "conclusion": null, "html_url": null},
        ]),
    );
    hub.put_statuses(
        &commit.clone(),
        json!([
            {"context": "review-settled", "state": "success", "target_url": null},
            {"context": "proof", "state": "failure", "target_url": "https://remi/proof/1"},
        ]),
    );
    // Something else pushed to the train branch counts for nothing.
    let pushed = format!("{:0>40}", "dead");
    hub.put_checks(&pushed.clone(),
        json!([{"id": 4, "name": "check / check", "app": {"slug": "github-actions"}, "status": "completed", "conclusion": "failure", "html_url": null}]),
    );
    hub.change(&pushed, TRUNK, "pushed");
    hub.set_branch(REMI, &train_branch(id), &pushed);
    step_once(&mut store, &hub);
    step_once(&mut store, &hub);
    let evidence: Vec<(String, conary_core::op::Outcome)> = store
        .ledger()
        .candidate(id)
        .unwrap()
        .evidence
        .iter()
        .map(|e| (e.check.clone(), e.result))
        .collect();
    use conary_core::op::Outcome::{Fail, Pass};
    assert_eq!(
        evidence,
        [("check / check".into(), Pass), ("proof".into(), Fail)]
    );
}

#[test]
fn the_gate_is_green_only_once_every_check_passed_and_the_required_ones_reported_attested() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = store(&dir);
    let hub = github(&[3]);
    join_all(&mut store, &hub, &[3]);
    let required = Settings {
        require: vec!["check / check".into(), "proof".into()],
        ..settings()
    };
    let step_req = |store: &mut Store, hub: &Hub| {
        step(store, hub, hub, &config(), &repo(), &required).unwrap()
    };
    // No check at all is no pass, and names nothing to wait on but what's
    // required.
    let stepped = step_req(&mut store, &hub);
    let (id, _) = gating(&stepped);
    assert_eq!(waiting(&stepped), ["check / check", "proof"]);
    let commit = commit_of(&store, id);
    hub.put_checks(
        &commit.clone(),
        json!([
            {"id": 5, "name": "check / check", "app": {"slug": "github-actions"}, "status": "completed", "conclusion": "success",
             "html_url": null, "started_at": "2026-10-29T11:00:00Z"},
            {"id": 6, "name": "slow", "status": "in_progress", "conclusion": null,
             "html_url": null, "started_at": "2026-10-29T11:00:00Z"},
        ]),
    );
    hub.attest_passes(&commit);
    assert_eq!(waiting(&step_req(&mut store, &hub)), ["slow", "proof"]);
    hub.ci(
        &commit,
        &[("check / check", "success"), ("slow", "skipped")],
    );
    // The proof job hasn't posted, and the steward's own word isn't a check.
    hub.put_statuses(
        &commit.clone(),
        json!([{"context": "review-settled", "state": "success", "target_url": null},
               {"context": CONTEXT, "state": "pending", "target_url": null}]),
    );
    assert_eq!(waiting(&step_req(&mut store, &hub)), ["proof"]);
    hub.put_statuses(
        &commit.clone(),
        json!([{"context": "proof", "state": "pending", "target_url": null}]),
    );
    assert_eq!(waiting(&step_req(&mut store, &hub)), ["proof"]);
    // A status of a required check is no word on it at all: no status
    // carries an attestation, so it can't make the candidate green, and
    // its failure can't make it red. The gate waits on the check.
    for state in ["success", "failure", "error"] {
        hub.put_statuses(
            &commit.clone(),
            json!([{"context": "proof", "state": state, "target_url": null},
                   {"context": "proof", "state": "pending", "target_url": null}]),
        );
        let stepped = step_req(&mut store, &hub);
        assert_eq!(stepped.verdicts, [], "{state}");
        assert_eq!(waiting(&stepped), ["proof"], "{state}");
    }
    // A required job that passed, attested by its producer, is.
    hub.put_statuses(&commit, json!([]));
    hub.ci(
        &commit,
        &[("check / check", "success"), ("proof", "success")],
    );
    let stepped = step_req(&mut store, &hub);
    assert_eq!(stepped.verdicts, [(id, Verdict::Green)]);
    assert_eq!(stepped.landed, [3]);
}

#[test]
fn each_checks_latest_run_is_its_word() {
    // The verdict on a candidate whose commit has these runs and statuses,
    // or none while it waits.
    let gate = |runs: Vec<Value>, statuses: Value| {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github(&[3]);
        join_all(&mut store, &hub, &[3]);
        let (id, _) = gating(&step_once(&mut store, &hub));
        let commit = commit_of(&store, id);
        hub.put_checks(&commit.clone(), Value::Array(runs));
        hub.attest_passes(&commit);
        hub.put_statuses(&commit, statuses);
        step_once(&mut store, &hub).verdicts.first().map(|v| v.1)
    };
    // A run of the gate in a suite, an Actions job: done with
    // `conclusion`, else queued.
    let run = |id: u64, suite: u64, conclusion: Option<&str>, started: Option<&str>| {
        json!({"id": id, "name": "check / check", "check_suite": {"id": suite}, "html_url": null,
               "app": {"slug": "github-actions"},
               "status": if conclusion.is_some() { "completed" } else { "queued" },
               "conclusion": conclusion, "started_at": started})
    };
    let at = Some("2026-10-29T11:00:00Z");

    // A rerun's runs come in no order the train can count on: the later
    // run is the check's word.
    for (first, then, verdict) in [
        ("failure", "success", Verdict::Green),
        ("success", "failure", Verdict::Red),
    ] {
        let mut runs = vec![run(7, 1, Some(first), at), run(8, 1, Some(then), at)];
        assert_eq!(gate(runs.clone(), json!([])), Some(verdict));
        runs.reverse();
        assert_eq!(gate(runs, json!([])), Some(verdict));
    }
    // Whether it started says nothing about which is later: an earlier
    // skipped run that never started doesn't hide the rerun that failed,
    // and a rerun still queued keeps the gate waiting.
    let skipped_then_failed = vec![
        run(7, 1, Some("skipped"), None),
        run(8, 1, Some("failure"), at),
    ];
    assert_eq!(gate(skipped_then_failed, json!([])), Some(Verdict::Red));
    let failed_then_queued = vec![run(7, 1, Some("failure"), at), run(8, 1, None, None)];
    assert_eq!(gate(failed_then_queued, json!([])), None);
    // Runs of one name in two suites (two workflows, or two Apps) are two
    // checks.
    for (a, b) in [("success", "failure"), ("failure", "success")] {
        // The one that failed failed its second try as well.
        let failed_in = if a == "failure" { 1 } else { 2 };
        let runs = vec![
            run(7, 1, Some(a), at),
            run(8, 2, Some(b), at),
            run(9, failed_in, Some("failure"), at),
        ];
        assert_eq!(gate(runs, json!([])), Some(Verdict::Red));
    }
    // A status of a check that isn't required is a check of its own: its
    // failure is red. One of the required gate's name can attest nothing,
    // so it says nothing: the gate's attested pass is green beside it.
    let failed =
        |context: &str| json!([{"context": context, "state": "failure", "target_url": null}]);
    assert_eq!(
        gate(vec![run(7, 1, Some("success"), at)], failed("lint")),
        Some(Verdict::Red)
    );
    assert_eq!(
        gate(
            vec![run(7, 1, Some("success"), at)],
            failed("check / check")
        ),
        Some(Verdict::Green)
    );
}

/// A candidate of #3 gating, with its gate's one run passed but not yet
/// attested: the run's id.
fn gating_unattested(store: &mut Store, hub: &Hub) -> (CandidateId, String, u64) {
    join_all(store, hub, &[3]);
    let (id, _) = gating(&step_once(store, hub));
    let commit = commit_of(store, id);
    hub.put_checks(
        &commit.clone(),
        json!([{"id": 9, "name": "check / check", "app": {"slug": "github-actions"}, "status": "completed", "conclusion": "success",
                "html_url": "https://github.com/FieldmouseWorks/remi/actions/runs/90/job/9",
                "started_at": "2026-10-29T11:00:00Z"}]),
    );
    (id, commit, 9)
}

#[test]
fn a_required_pass_waits_for_its_attestation_and_then_lands_on_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = store(&dir);
    let hub = github(&[3]);
    let (id, commit, run) = gating_unattested(&mut store, &hub);
    // Its pass alone is no green: the gate waits, and says why.
    let stepped = step_once(&mut store, &hub);
    assert_eq!(gating(&stepped).0, id);
    assert_eq!(
        waiting(&stepped),
        ["check / check: its run 90 kept no attestation"]
    );
    assert!(stepped.verdicts.is_empty());
    // Once the job's attestation is there, it lands on it, and the
    // evidence keeps it as it was checked.
    let file = hub.attestation(&commit, run);
    hub.attest(run, &file);
    let stepped = step_once(&mut store, &hub);
    assert_eq!(stepped.verdicts, [(id, Verdict::Green)]);
    assert_eq!(stepped.landed, [3]);
    let evidence = &store.ledger().candidate(id).unwrap().evidence;
    let (statement, token) = file.trim_end().rsplit_once('\n').unwrap();
    assert_eq!(
        evidence.last().unwrap().attest,
        Some(Attest::GithubToken {
            statement: format!("{statement}\n"),
            token: token.into(),
        })
    );
    // The unattested pass is in it too, as it was seen first.
    assert_eq!(
        evidence
            .iter()
            .map(|e| e.attest.is_some())
            .collect::<Vec<_>>(),
        [false, true]
    );
}

#[test]
fn an_attestation_already_checked_isnt_read_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = store(&dir);
    let hub = github(&[3]);
    let required = Settings {
        require: vec!["check / check".into(), "proof".into()],
        ..settings()
    };
    let (id, commit, run) = gating_unattested(&mut store, &hub);
    hub.attest(run, &hub.attestation(&commit, run));
    let step_req = |store: &mut Store, hub: &Hub| {
        step(store, hub, hub, &config(), &repo(), &required).unwrap()
    };
    // Waiting on the proof job, step after step.
    for _ in 0..3 {
        assert_eq!(waiting(&step_req(&mut store, &hub)), ["proof"]);
    }
    assert_eq!(hub.count(Call::Artifact), 1);
    let attested = |store: &Store| {
        store
            .ledger()
            .candidate(id)
            .unwrap()
            .evidence
            .iter()
            .filter(|e| e.attest.is_some())
            .count()
    };
    assert_eq!(attested(&store), 1);
    // The proof job passes: the gate job's attestation isn't its own.
    let proof = json!({"id": 19, "name": "proof", "app": {"slug": "github-actions"},
                       "status": "completed", "conclusion": "success",
                       "html_url": "https://github.com/FieldmouseWorks/remi/actions/runs/190/job/19",
                       "started_at": "2026-10-29T11:05:00Z"});
    hub.add_check(&commit, proof);
    assert_eq!(
        waiting(&step_req(&mut store, &hub)),
        ["proof: its run 190 kept no attestation"]
    );
    hub.attest(19, &hub.attestation(&commit, 19));
    assert_eq!(step_req(&mut store, &hub).verdicts, [(id, Verdict::Green)]);
    assert_eq!(hub.count(Call::Artifact), 2);
    assert_eq!(attested(&store), 2);
}

#[test]
fn an_attestation_kept_from_a_signer_the_machine_no_longer_names_counts_for_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = store(&dir);
    let hub = github(&[3]);
    let required = Settings {
        require: vec!["check / check".into(), "proof".into()],
        ..settings()
    };
    let (_, commit, run) = gating_unattested(&mut store, &hub);
    hub.attest(run, &hub.attestation(&commit, run));
    let stepped = step(&mut store, &hub, &hub, &config(), &repo(), &required).unwrap();
    assert_eq!(waiting(&stepped), ["proof"]);
    // Kept in the candidate's evidence, by the signer named then. Named
    // another, the machine reads it again, and it's no pass of that one's.
    let mut moved = required.clone();
    moved.trust.signer = "Acme/other/.github/workflows/gate.yml".parse().unwrap();
    let stepped = step(&mut store, &hub, &hub, &config(), &repo(), &moved).unwrap();
    assert_eq!(
        waiting(&stepped),
        [
            "proof".to_owned(),
            format!(
                "check / check: {ARTIFACT}0: its token was asked for by \"{}@{}\"",
                testing::SIGNER,
                testing::SIGNER_SHA
            )
        ]
    );
    assert_eq!(hub.count(Call::Artifact), 2);
}

#[test]
fn an_attestation_of_another_commit_run_or_tree_doesnt_count() {
    // Each attestation, kept in the gate run's artifacts, as the only one.
    let waits = |forged: &dyn Fn(&Hub, &str, u64) -> String| {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github(&[3]);
        let (_, commit, run) = gating_unattested(&mut store, &hub);
        let file = forged(&hub, &commit, run);
        hub.attest(run, &file);
        let stepped = step_once(&mut store, &hub);
        assert!(stepped.verdicts.is_empty());
        waiting(&stepped)
    };
    let other = "d".repeat(40);
    // Another commit's honest attestation, replayed.
    let why = waits(&|hub, _, run| {
        hub.change(&other, TRUNK, "other");
        hub.attestation(&other, run)
    });
    assert!(why[0].contains("its token is for"), "{why:?}");
    // Another run's, on this commit.
    let why = waits(&|hub, commit, _| hub.attestation(commit, 8));
    assert!(why[0].contains("check run Some(8)'s"), "{why:?}");
    // On another tree.
    let why = waits(&|_, commit, run| {
        let s = testing::statement(commit, &"e".repeat(40), "pass");
        let c = testing::claims("FieldmouseWorks/remi", commit, run, &s);
        testing::file(&s, &testing::token(&c))
    });
    assert!(why[0].contains("it ran on tree"), "{why:?}");
    // Another repo's.
    let why = waits(&|hub, commit, run| {
        let tree = hub.tree_at(commit);
        let s = testing::statement(commit, &tree, "pass");
        let c = testing::claims("FieldmouseWorks/burrow", commit, run, &s);
        testing::file(&s, &testing::token(&c))
    });
    assert!(
        why[0].contains("its token is FieldmouseWorks/burrow's"),
        "{why:?}"
    );
}

#[test]
fn only_the_named_ci_at_a_commit_on_its_main_signs() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = store(&dir);
    let hub = github(&[3]);
    let (id, commit, run) = gating_unattested(&mut store, &hub);
    hub.attest(run, &hub.attestation(&commit, run));
    // The signer's main hasn't got its commit: a branch's copy of the
    // workflow could sign anything.
    hub.set_signer(&[&"e".repeat(40)]);
    let stepped = step_once(&mut store, &hub);
    assert!(stepped.verdicts.is_empty());
    assert_eq!(
        waiting(&stepped),
        [format!(
            "check / check: {ARTIFACT}0: signed by .github/workflows/gate.yml at {}, which isn't on Acme/ci's default branch",
            testing::SIGNER_SHA
        )]
    );
    // Once main has it, behind its tip, it counts.
    hub.set_signer(&[testing::SIGNER_SHA, &"e".repeat(40)]);
    let signer = testing::signer().repo.to_string();
    let tip = hub.branch_at(&signer, "main").unwrap();
    assert_ne!(tip, testing::SIGNER_SHA);
    assert!(hub.reaches(&tip, testing::SIGNER_SHA));
    let stepped = step_once(&mut store, &hub);
    assert_eq!(stepped.verdicts, [(id, Verdict::Green)]);
}

#[test]
fn a_pass_counts_only_from_a_runner_started_fresh_for_it() {
    // The gate's job on `runner`, attested with its token's claims changed
    // by `claims`, under `fresh`: whether it lands, or why not.
    let lands = |runner: &str, claims: fn(&mut Value), fresh: Option<&str>| {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github(&[3]);
        let (id, commit, run) = gating_unattested(&mut store, &hub);
        hub.ran_on(run, runner);
        let tree = hub.tree_at(&commit);
        let s = testing::statement(&commit, &tree, "pass");
        let mut c = testing::claims("FieldmouseWorks/remi", &commit, run, &s);
        claims(&mut c);
        hub.attest(run, &testing::file(&s, &testing::token(&c)));
        let mut settings = settings();
        settings.trust.fresh = fresh.map(Into::into);
        let stepped = step(&mut store, &hub, &hub, &config(), &repo(), &settings).unwrap();
        if stepped.verdicts == [(id, Verdict::Green)] {
            Ok(())
        } else {
            Err(waiting(&stepped))
        }
    };
    let as_is = |_: &mut Value| {};
    let hosted = |c: &mut Value| c["runner_environment"] = json!("github-hosted");
    lands("fresh-remi-9", as_is, Some(FRESH)).unwrap();
    // A runner that takes job after job: one before could have signed.
    let why = lands("remi-actions-runner", as_is, Some(FRESH)).unwrap_err();
    assert_eq!(
        why,
        [format!(
            "check / check: {ARTIFACT}0: it ran on remi-actions-runner, which wasn't started fresh for it"
        )]
    );
    // A name only starts like it, or no prefix at all.
    lands("remi-fresh-remi-9", as_is, Some(FRESH)).unwrap_err();
    lands("fresh-remi-9", as_is, None).unwrap_err();
    lands("fresh-remi-9", as_is, Some("")).unwrap_err();
    // GitHub's own runners are a VM for each job, whatever their names.
    lands("GitHub Actions 3", hosted, Some(FRESH)).unwrap();
    lands("GitHub Actions 3", hosted, None).unwrap();
}

#[test]
fn a_required_job_that_was_skipped_attests_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = store(&dir);
    let hub = github(&[3]);
    join_all(&mut store, &hub, &[3]);
    let (id, _) = gating(&step_once(&mut store, &hub));
    let commit = commit_of(&store, id);
    hub.ci(&commit, &[("check / check", "skipped")]);
    assert_eq!(
        waiting(&step_once(&mut store, &hub)),
        ["check / check: it concluded skipped, which attests nothing"]
    );
}

#[test]
fn red_needs_no_attestation_and_a_check_not_required_needs_none_to_pass() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = store(&dir);
    let hub = github(&[3, 4]);
    join_all(&mut store, &hub, &[3]);
    let (id, _) = gating(&step_once(&mut store, &hub));
    // A check failed: red, with nothing attested, and the required one's
    // attestation not even read.
    hub.ci(
        &commit_of(&store, id),
        &[("check / check", "success"), ("lint", "failure")],
    );
    hub.fails_again(&commit_of(&store, id));
    assert_eq!(step_once(&mut store, &hub).verdicts, [(id, Verdict::Red)]);
    assert_eq!(hub.count(Call::Artifact), 0);
    // A pass of a check that isn't required counts unattested beside the
    // required one's.
    join_all(&mut store, &hub, &[4]);
    let (id, _) = gating(&step_once(&mut store, &hub));
    let commit = commit_of(&store, id);
    hub.ci(
        &commit,
        &[("check / check", "success"), ("lint", "success")],
    );
    // Only the required one's job attested it.
    let lint = hub
        .checks_on(&commit)
        .into_iter()
        .find(|r| r.name == "lint")
        .unwrap();
    hub.forget_artifacts(Some(lint.id));
    let stepped = step_once(&mut store, &hub);
    assert_eq!(stepped.verdicts, [(id, Verdict::Green)]);
}

#[test]
fn a_train_with_nothing_required_doesnt_step() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = store(&dir);
    let hub = github(&[3]);
    join_all(&mut store, &hub, &[3]);
    let none = Settings {
        require: Vec::new(),
        ..settings()
    };
    assert!(matches!(
        step(&mut store, &hub, &hub, &config(), &repo(), &none),
        Err(TrainError::NothingRequired)
    ));
    // Nothing was built.
    assert_eq!(hub.names(REMI), ["main"]);
}

/// A candidate a train said green before a required check's pass counted
/// only attested: its commit's runs passed, recorded as its evidence with
/// no attestation, and then its green.
fn green_unattested(store: &mut Store, hub: &Hub, prs: &[u64]) -> CandidateId {
    join_all(store, hub, prs);
    let (id, _) = gating(&step_once(store, hub));
    hub.ci(&commit_of(store, id), &[("check / check", "success")]);
    hub.forget_artifacts(None);
    step_once(store, hub);
    store
        .record(Body::Verdict {
            candidate: id,
            verdict: Verdict::Green,
        })
        .unwrap();
    assert!(store.ledger().candidate(id).unwrap().green_unattested());
    id
}

#[test]
fn a_green_on_passes_nobody_attested_merges_nothing_and_is_built_again() {
    // A step stopped as it went to land the first: its head says it's
    // landing, and nothing's merged.
    let dir = tempfile::tempdir().unwrap();
    let mut store = store(&dir);
    let hub = github(&[3, 5]);
    let old = green_unattested(&mut store, &hub, &[3, 5]);
    let landing = format!("landing with candidate {old}");
    hub.mark(&repo().to_string(), &head(3), Mark::Landing, &landing, None)
        .unwrap();
    let stepped = step_once(&mut store, &hub);
    assert_eq!(stepped.verdicts, [(old, Verdict::Dropped)]);
    assert!(stepped.landed.is_empty() && stepped.refused.is_empty());
    assert_eq!(hub.held(REMI, "main"), Vec::<String>::new());
    assert_eq!(hub.latest(&head(3)), Some(Mark::Waiting));
    assert_eq!(hub.marked(), [(head(3), Mark::Landing)]);
    // Built again, and gated as a candidate is now: it lands once its pass
    // is attested.
    let (new, prs) = gating(&stepped);
    assert_ne!(new, old);
    assert_eq!(prs, [3, 5]);
    hub.ci(&commit_of(&store, new), &[("check / check", "success")]);
    let stepped = step_once(&mut store, &hub);
    assert_eq!(stepped.verdicts, [(new, Verdict::Green)]);
    assert_eq!((stepped.landed, stepped.finished), (vec![3, 5], vec![new]));
}

#[test]
fn a_green_on_passes_nobody_attested_has_a_merge_it_made_recorded_and_makes_no_more() {
    // A step landed the first and stopped before the second.
    let dir = tempfile::tempdir().unwrap();
    let mut store = store(&dir);
    let hub = github(&[3, 5]);
    let old = green_unattested(&mut store, &hub, &[3, 5]);
    let full = repo().to_string();
    let landing = format!("landing with candidate {old}");
    hub.mark(&full, &head(3), Mark::Landing, &landing, None)
        .unwrap();
    assert_eq!(
        hub.land(&full, 3, &head(3), &message()).unwrap(),
        PrMerge::Merged
    );
    let stepped = step_once(&mut store, &hub);
    // Its merge is recorded through it, never made again, and the rest is
    // built again.
    let three = store.ledger().by_pr(&repo(), 3).unwrap();
    assert_eq!(three.landing.as_ref().unwrap().candidate, Some(old));
    let c = store.ledger().candidate(old).unwrap();
    assert_eq!(
        (c.state.clone(), c.landed.clone()),
        (State::Dropped, vec![three.id])
    );
    assert_eq!(stepped.verdicts, [(old, Verdict::Dropped)]);
    assert!(stepped.landed.is_empty() && stepped.refused.is_empty());
    assert_eq!(hub.held(REMI, "main"), [head(3)]);
    assert_ne!(hub.latest(&head(5)), Some(Mark::Landing));
    let (new, prs) = gating(&stepped);
    assert_eq!(prs, [5]);
    hub.ci(&commit_of(&store, new), &[("check / check", "success")]);
    let stepped = step_once(&mut store, &hub);
    assert_eq!((stepped.landed, stepped.finished), (vec![5], vec![new]));
    assert_eq!(hub.held(REMI, "main"), [3, 5].map(head));
}

#[test]
fn another_apps_run_of_a_required_check_says_nothing_of_the_candidate() {
    // Beside the gate's attested Actions pass, another App's unsigned run
    // of the gate's name, failed, passed or still going, neither turns the
    // candidate red nor keeps it waiting, on a pass nothing can attest
    // included.
    for (conclusion, status) in [
        (Some("failure"), "completed"),
        (Some("success"), "completed"),
        (None, "in_progress"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github(&[3]);
        join_all(&mut store, &hub, &[3]);
        let (id, _) = gating(&step_once(&mut store, &hub));
        let commit = commit_of(&store, id);
        hub.ci(&commit, &[("check / check", "success")]);
        hub.add_check(
            &commit,
            json!({"id": 9001, "name": "check / check", "status": status,
                   "conclusion": conclusion, "app": {"slug": "another-app"}}),
        );
        let stepped = step_once(&mut store, &hub);
        assert_eq!(stepped.verdicts, [(id, Verdict::Green)], "{conclusion:?}");
        assert_eq!(stepped.landed, [3], "{conclusion:?}");
    }
}
