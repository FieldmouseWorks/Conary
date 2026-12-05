//! A check the machine requires attested (`evidence.require`) takes its
//! state only from a run that may attest it (Conary#692): a GitHub Actions
//! job, or one a trusted producer signed. A status of its name, or another
//! App's unsigned run, says nothing of it: no pass, no failure, no run.
//! Every other context reads as it did. On a head that lands itself, a job
//! of its name reads green only once its attestation holds, as the landing
//! gate asks it, which is read once for each run: a job a workflow the PR
//! edited makes, which the machine's signer didn't run, is not yet proved.
use super::flow_pass_case::{Case, REPO};
use super::head;
use crate::api::Source;
use crate::attest::testing;
use crate::flow::*;
use crate::sim::Call;
use serde_json::json;

fn landed(c: &Case) -> bool {
    c.hub.pull(REPO, 3).unwrap().is_merged()
}

/// The decision of a dry pass.
fn next(c: &Case) -> Next {
    let reports = c.pass(jobs::now(), true);
    assert_eq!(reports[0].error, None);
    reports[0].next.clone().unwrap()
}

/// Waiting on CI for the required `check`, with nothing landed.
fn waits_on_check(c: &Case, why: &str) {
    let n = next(c);
    assert_eq!(
        (n.stage, n.step),
        (Stage::Ci, Step::Wait { until: None }),
        "{why}: {}",
        n.description
    );
    assert!(n.description.contains("check"), "{why}: {}", n.description);
    assert!(!landed(c), "{why}");
}

/// Another App's unsigned run of `name` on the head: `conclusion`, or
/// still going.
fn stand_in(c: &Case, name: &str, conclusion: Option<&str>) {
    let id = c.hub.run_id();
    let status = if conclusion.is_some() {
        "completed"
    } else {
        "in_progress"
    };
    c.hub.add_check(
        &head(3),
        json!({"id": id, "name": name, "status": status, "conclusion": conclusion,
               "app": {"slug": "another-app"}}),
    );
}

#[test]
fn a_status_under_a_required_name_says_nothing_of_it() {
    for state in ["success", "failure", "error", "pending"] {
        // Alone, the check has no word: it's pending, and the PR waits on
        // CI rather than on the landing gate's refusal every pass.
        let c = Case::new();
        c.clean_review();
        c.hub.remove_check(&head(3), "check");
        c.hub
            .post_status(&head(3), json!({"context": "check", "state": state}));
        waits_on_check(&c, state);
        // Beside the check's attested run, in any spelling, it changes
        // nothing: the PR lands.
        let c = Case::new();
        c.clean_review();
        c.hub
            .post_status(&head(3), json!({"context": "Check", "state": state}));
        let reports = c.pass(jobs::now(), false);
        assert_eq!(reports[0].error, None, "{state}");
        assert!(landed(&c), "{state}: {:?}", reports[0].next);
    }
    // A status of a context that isn't required is CI, as it was.
    let c = Case::new();
    c.clean_review();
    c.hub
        .post_status(&head(3), json!({"context": "lint", "state": "failure"}));
    c.pass(jobs::now(), false);
    assert!(!landed(&c), "a failed ordinary status");
}

#[test]
fn another_apps_run_of_a_required_name_says_nothing_of_it() {
    // Beside the check's attested Actions run, whatever it says or while it
    // runs: the PR lands.
    for conclusion in [Some("failure"), Some("success"), None] {
        let c = Case::new();
        c.clean_review();
        stand_in(&c, "check", conclusion);
        let reports = c.pass(jobs::now(), false);
        assert_eq!(reports[0].error, None, "{conclusion:?}");
        assert!(landed(&c), "{conclusion:?}: {:?}", reports[0].next);
    }
    // Alone, its pass is no pass: the PR waits on CI for the check.
    let c = Case::new();
    c.clean_review();
    c.hub.remove_check(&head(3), "check");
    stand_in(&c, "check", Some("success"));
    waits_on_check(&c, "a stand-in's pass alone");
}

#[test]
fn a_required_check_a_trusted_producer_signed_counts() {
    // Not an Actions job, but a service the machine trusts for the check
    // signed its pass on this head: that's the check's word, and it lands.
    let mut c = Case::new();
    c.clean_review();
    c.hub.remove_check(&head(3), "check");
    c.produce(&head(3), "check", Some("success"));
    let reports = c.pass(jobs::now(), false);
    assert_eq!(reports[0].error, None);
    assert!(landed(&c), "{:?}", reports[0].next);
}

/// A job named `name` on the head, in check suite `suite` when given,
/// from a workflow the PR edited: GitHub signed its token, for its own run,
/// but for the PR's workflow at its head, not the machine's signer. So its
/// attestation doesn't count.
fn edited_job(c: &Case, name: &str, suite: Option<u64>) -> u64 {
    let id = c.hub.run_id();
    let mut run = json!({"id": id, "name": name, "status": "completed",
        "conclusion": "success", "started_at": "2026-11-01T00:00:00Z",
        "app": {"slug": "github-actions"}});
    if let Some(suite) = suite {
        run["check_suite"] = json!({"id": suite});
    }
    c.hub.add_check(&head(3), run);
    let tree = crate::branches::Branches::tree(&c.hub, REPO, &head(3)).unwrap();
    let statement = testing::statement(&head(3), &tree, "pass");
    let mut claims = testing::claims(REPO, &head(3), id, &statement);
    claims["job_workflow_ref"] =
        json!(format!("{REPO}/.github/workflows/gate.yml@refs/heads/edit"));
    claims["job_workflow_sha"] = json!(head(3));
    c.hub
        .attest(id, &testing::file(&statement, &testing::token(&claims)));
    id
}

/// What one real pass decided, which met no error.
fn decided(c: &Case) -> Next {
    let reports = c.pass(jobs::now(), false);
    assert_eq!(reports[0].error, None);
    reports[0].next.clone().unwrap()
}

/// Waiting on CI for `check`, not yet proved, with nothing landed: not at
/// the landing gate's refusal.
fn waits_unproved(c: &Case, n: &Next) {
    assert_eq!(
        (n.stage, &n.step),
        (Stage::Ci, &Step::Wait { until: None }),
        "{}",
        n.description
    );
    assert!(
        n.description.contains("check (not yet proved)"),
        "{}",
        n.description
    );
    assert!(!landed(c));
}

/// The calls checking a CI attestation makes.
fn attestation_reads(c: &Case) -> [usize; 4] {
    [Call::Job, Call::Artifacts, Call::Artifact, Call::Keys].map(|call| c.hub.count(call))
}

#[test]
fn a_required_name_from_a_workflow_the_pr_edited_is_not_yet_proved() {
    let c = Case::new();
    c.clean_review();
    c.hub.remove_check(&head(3), "check");
    let edited = edited_job(&c, "check", None);
    waits_unproved(&c, &decided(&c));
    let kept = c.record().proved;
    assert_eq!(kept.keys().copied().collect::<Vec<_>>(), [edited]);
    let why = kept[&edited].not.clone().unwrap();
    assert!(why.contains("its token was asked for by"), "{why}");
    // Its verdict is kept: a pass over the same runs asks GitHub nothing
    // more of its attestation.
    let asked = attestation_reads(&c);
    waits_unproved(&c, &decided(&c));
    assert_eq!(attestation_reads(&c), asked);
    // The real gate's attested run of the name is still what lands it: a
    // new run, asked of once, and only its verdict is kept.
    let real = c.sign_check(&head(3), "check", None);
    let reports = c.pass(jobs::now(), false);
    assert_eq!(reports[0].error, None);
    assert!(landed(&c), "{:?}", reports[0].next);
    let kept = c.record().proved;
    assert_eq!(kept.keys().copied().collect::<Vec<_>>(), [real]);
    assert_eq!(kept[&real].not, None);
}

#[test]
fn beside_the_real_gate_a_job_the_pr_edited_in_still_is_not_proved() {
    // Its own workflow beside the gate's, both effective: the landing gate
    // asks every run of the name, so the reader does too.
    let c = Case::new();
    c.clean_review();
    c.hub.remove_check(&head(3), "check");
    for (suite, workflow) in [(1, "flake"), (2, "edited")] {
        c.hub.edit_flow(REPO, 3, |s| {
            s.suites.insert(
                suite,
                Suite {
                    status: "completed".into(),
                    conclusion: Some("success".into()),
                    app: "github-actions".into(),
                    workflow: Some(Workflow {
                        id: workflow.into(),
                        name: workflow.into(),
                        path: Some(format!(".github/workflows/{workflow}.yml")),
                        run: None,
                    }),
                },
            );
        });
    }
    let real = c.hub.run_id();
    c.hub.add_check(
        &head(3),
        json!({"id": real, "name": "check", "status": "completed", "conclusion": "success",
               "check_suite": {"id": 1}, "app": {"slug": "github-actions"}}),
    );
    c.attest_run(&head(3), real, None);
    let edited = edited_job(&c, "check", Some(2));
    waits_unproved(&c, &decided(&c));
    let kept = c.record().proved;
    assert_eq!(kept[&real].not, None);
    assert!(kept[&edited].not.is_some());
}

#[test]
fn a_train_prs_head_is_not_asked_its_required_checks() {
    // The train asks them of its candidate: an unproved run of the gate's
    // name on the head keeps nothing from joining, and isn't read.
    let c = super::flow_pass_train::train_repo();
    let gate = c.config.evidence.as_ref().unwrap().require[0].clone();
    edited_job(&c, &gate, None);
    let n = decided(&c);
    assert_eq!(n.step, Step::JoinTrain, "{}", n.description);
    assert!(c.record().proved.is_empty());
}

#[test]
fn a_required_runs_attestation_github_doesnt_answer_is_asked_again() {
    // A read GitHub didn't answer is no verdict: the check isn't proved,
    // its lookup is named degraded, nothing is kept, and the next pass asks
    // again, and lands.
    let c = Case::new();
    c.clean_review();
    c.hub.fail(Call::Artifacts);
    let n = decided(&c);
    waits_unproved(&c, &n);
    assert_eq!(
        n.degraded.first().map(|d| &d.what),
        Some(&Degraded::Lookup {
            check: "check".into()
        }),
        "{n:?}"
    );
    assert!(c.record().proved.is_empty());
    c.hub.heal(Call::Artifacts);
    let reports = c.pass(jobs::now(), false);
    assert_eq!(reports[0].error, None);
    assert!(landed(&c), "{:?}", reports[0].next);
}

#[test]
fn a_degraded_lookup_the_reader_answers_later_clears() {
    // A job the PR edited in never reaches the landing gate: its check's
    // lookup that GitHub didn't answer is answered by the reader's next
    // ask, which clears it, and the check is still not proved.
    let c = Case::new();
    c.clean_review();
    c.hub.remove_check(&head(3), "check");
    edited_job(&c, "check", None);
    c.hub.fail(Call::Artifacts);
    let n = decided(&c);
    waits_unproved(&c, &n);
    assert_eq!(n.degraded.len(), 1, "{n:?}");
    c.hub.heal(Call::Artifacts);
    let n = decided(&c);
    waits_unproved(&c, &n);
    assert!(n.degraded.is_empty(), "{n:?}");
}

#[test]
fn a_proved_runs_verdict_is_asked_once() {
    // While the PR waits on its review, its proved `check` is asked of
    // GitHub on the first pass alone.
    let c = Case::new();
    decided(&c);
    let asked = attestation_reads(&c);
    assert!(asked.iter().all(|n| *n > 0), "{asked:?}");
    assert_eq!(c.record().proved.values().next().unwrap().not, None);
    decided(&c);
    decided(&c);
    assert_eq!(attestation_reads(&c), asked);
}

#[test]
fn a_required_run_that_skipped_is_not_proved() {
    // The landing gate admits only a successful run of a required name; a
    // skipped one reads as not yet proved, which needs no read of GitHub.
    let c = Case::new();
    c.clean_review();
    c.hub.remove_check(&head(3), "check");
    let id = c.hub.run_id();
    c.hub.add_check(
        &head(3),
        json!({"id": id, "name": "check", "status": "completed", "conclusion": "skipped",
               "app": {"slug": "github-actions"}}),
    );
    waits_unproved(&c, &decided(&c));
    let why = c.record().proved[&id].not.clone().unwrap();
    assert!(why.contains("not successful"), "{why}");
    assert_eq!(c.hub.count(Call::Job), 0);
}
