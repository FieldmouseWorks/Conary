//! A train repo's pass steps its train once its PRs are seen to, under the
//! repository's lock (burrow#1280): stepping is landing, so it's the landing
//! owner's, and conaryd holds the repos it lands.
use super::flow_pass_case::{Case, REPO};
use super::head;
use crate::flow::*;
use crate::sim::{Call, On};
use crate::train::{Mark, train_branch};
use conary_core::ledger::State;
use conary_core::plugin::FixResult;

const GATE: &str = "fresh / check";

/// A repo whose gate runs only in its train's candidates, as remi's does.
pub(super) fn train_repo() -> Case {
    let mut c = Case::new();
    c.clean_review();
    c.config.settings.train = true;
    c.config.evidence.as_mut().unwrap().require = vec![GATE.into()];
    c
}

fn repo() -> conary_core::op::Repo {
    REPO.parse().unwrap()
}

/// The candidate in flight, and the commit its gate runs on.
pub(super) fn in_flight(c: &Case) -> Option<(conary_core::CandidateId, String)> {
    let store = c.store.borrow();
    let ledger = store.ledger();
    let id = ledger.train(&repo())?.in_flight()?;
    Some((id, ledger.candidate(id).unwrap().commit.to_string()))
}

pub(super) fn state(c: &Case, id: conary_core::CandidateId) -> State {
    c.store
        .borrow()
        .ledger()
        .candidate(id)
        .unwrap()
        .state
        .clone()
}

pub(super) fn joined(c: &Case) -> usize {
    c.store
        .borrow()
        .ledger()
        .train(&repo())
        .map_or(0, |t| t.joined().len())
}

/// The candidate's gate finished on its commit: a pass attested by its
/// producer, or a failure.
pub(super) fn gate(c: &Case, commit: &str, conclusion: &str) {
    c.hub.ci(commit, &[(GATE, conclusion)]);
    if conclusion == "success" {
        for run in c.hub.checks_on(commit) {
            c.hub.forget_artifacts(Some(run.id));
            c.attest_run(commit, run.id, None);
        }
    }
}

/// Every worker launched has ended, a fix's, with `result`.
fn fix_ended(c: &Case, result: FixResult) {
    for path in c.deferred.0.borrow_mut().drain(..) {
        let completion = jobs::Completion {
            at: jobs::now(),
            waited: 0,
            result: Some(Ok(conary_core::plugin::Response {
                contract: conary_core::plugin::CONTRACT.into(),
                by: conary_core::plugin::Identity {
                    engine: "fixture".into(),
                    session: None,
                },
                execution: None,
                answer: conary_core::plugin::Answer::Fix {
                    result: result.clone(),
                    answers: Some(Vec::new()),
                },
            })),
        };
        jobs::test_db::write_answer(&path, &completion);
    }
}

/// Each pass on the commit attested by its producer.
fn attest_passes(c: &Case, commit: &str) {
    for run in c.hub.checks_on(commit) {
        if run.conclusion.as_deref() == Some("success") {
            c.attest_run(commit, run.id, None);
        }
    }
}

/// Seated by the first pass, which steps the train after it: its
/// candidate is built and gating on its train branch.
pub(super) fn seated_and_gating(c: &Case) -> (conary_core::CandidateId, String) {
    let now = jobs::now();
    let reports = c.pass(now, false);
    assert_eq!(reports[0].error, None);
    assert_eq!(reports[0].next.as_ref().unwrap().step, Step::JoinTrain);
    let (id, commit) = in_flight(c).expect("the pass that seated it built its candidate");
    assert_eq!(state(c, id), State::Gating);
    assert_eq!(
        c.hub.branch_at(REPO, &train_branch(id)).as_deref(),
        Some(commit.as_str())
    );
    (id, commit)
}

#[test]
fn a_held_train_repos_pass_lands_its_green_candidate() {
    let c = train_repo();
    let (id, commit) = seated_and_gating(&c);
    // Gating: nothing lands while its gate runs.
    c.pass(jobs::now() + 1, false);
    assert_eq!(c.hub.count(Call::Land), 0);

    gate(&c, &commit, "success");
    let reports = c.pass(jobs::now() + 2, false);
    assert_eq!(reports[0].error, None);
    assert_eq!(c.hub.count(Call::Land), 1);
    assert!(c.hub.merged(REPO, 3).is_some());
    assert_eq!(c.hub.marked(), [(head(3), Mark::Landing)]);
    assert!(matches!(state(&c, id), State::Finished { .. }));
    // What it changed under the PR books its next pass at once.
    let next = reports[0].next.as_ref().unwrap();
    assert!(next.wait_until.is_some_and(|at| at <= jobs::now() + 3));
    // The pass it booked finds the PR closed, and nothing left to do.
    assert_eq!(c.pass(jobs::now() + 3, false).len(), 0);
}

#[test]
fn a_held_train_repos_pass_sends_a_red_candidate_away() {
    let c = train_repo();
    let (id, commit) = seated_and_gating(&c);
    gate(&c, &commit, "failure");
    c.hub.fails_again(&commit);
    c.pass(jobs::now() + 1, false);
    assert_eq!(c.hub.count(Call::Land), 0);
    assert!(c.hub.merged(REPO, 3).is_none());
    assert_eq!(state(&c, id), State::Red);
    assert_eq!(c.hub.marked(), [(head(3), Mark::Red)]);
    assert_eq!(joined(&c), 0);
    // The pass it booked hands the red PR to a fix, as the steward does.
    let after = c.pass(jobs::now() + 2, false);
    assert_eq!(after[0].error, None);
    let next = after[0].next.as_ref().unwrap();
    assert_eq!(
        (next.stage, &next.step),
        (Stage::Fix, &Step::HandFix(Kind::Red))
    );
}

#[test]
fn a_gate_that_failed_once_is_tried_again_and_lands_on_its_pass() {
    // Conary#554: the gate's own disk filled, and it said what a failing
    // test says, a failure.
    let c = train_repo();
    let (id, commit) = seated_and_gating(&c);
    gate(&c, &commit, "failure");
    c.pass(jobs::now() + 1, false);
    assert_eq!(state(&c, id), State::Gating);
    assert_eq!(c.hub.marked(), []);
    c.hub.finish_again(&commit, "success");
    attest_passes(&c, &commit);
    c.pass(jobs::now() + 2, false);
    assert!(matches!(state(&c, id), State::Finished { .. }));
    assert!(c.hub.merged(REPO, 3).is_some());
}

#[test]
fn a_pr_red_alone_rejoins_once_its_candidates_gate_passes() {
    for found in [
        FixResult::Unchanged,
        FixResult::Unable {
            why: "it doesn't fail here".into(),
        },
    ] {
        rejoins_after_a_fix_job_that(found);
    }
}

fn rejoins_after_a_fix_job_that(found: FixResult) {
    // Conary#554, as the ledger held it: red recorded, then a rerun passed.
    let c = train_repo();
    let (id, commit) = seated_and_gating(&c);
    gate(&c, &commit, "failure");
    c.hub.fails_again(&commit);
    c.pass(jobs::now() + 1, false);
    assert_eq!(state(&c, id), State::Red);
    c.hub.rerun_again(&commit, "success");
    attest_passes(&c, &commit);
    c.pass(jobs::now() + 2, false);
    assert_eq!(c.hub.latest(&head(3)), Some(Mark::Waiting));
    // The job the red started ends with nothing to push.
    fix_ended(&c, found);
    c.pass(jobs::now() + 3, false);
    c.pass(jobs::now() + 600, false);
    // Seated again in a candidate of its own: the red verdict stays.
    assert_eq!(state(&c, id), State::Red);
    assert_ne!(in_flight(&c).expect("it rejoined").0, id);
}

#[test]
fn an_idle_train_still_steps_to_release_a_pr_red_alone() {
    let c = train_repo();
    let (_, commit) = seated_and_gating(&c);
    gate(&c, &commit, "failure");
    c.hub.fails_again(&commit);
    c.pass(jobs::now() + 1, false);
    // Another PR lands since: nothing's in the train or in flight, and its
    // last candidate finished.
    super::flow_pass_slots::another(&c, 5);
    c.hub.post_status(
        &head(5),
        serde_json::json!({"context": "machine", "state": "success"}),
    );
    c.pass(jobs::now() + 2, false);
    let (later, landing) = in_flight(&c).expect("the other PR's candidate");
    gate(&c, &landing, "success");
    c.pass(jobs::now() + 3, false);
    assert!(matches!(state(&c, later), State::Finished { .. }));
    assert_eq!((joined(&c), in_flight(&c)), (0, None));
    assert_eq!(c.hub.latest(&head(3)), Some(Mark::Red));

    c.hub.rerun_again(&commit, "success");
    attest_passes(&c, &commit);
    // Refused, it stays held, and its own report says so.
    c.hub
        .refuse_with(On::from(Call::Mark).mark(Mark::Waiting), "Not Found");
    let reports = c.pass(jobs::now() + 4, false);
    let held = reports.iter().find(|r| r.pr == 3).unwrap();
    let error = held.error.as_deref().unwrap_or_default();
    assert!(error.contains("red alone"), "{error}");
    assert_eq!(c.hub.latest(&head(3)), Some(Mark::Red));
    c.hub.heal(Call::Mark);
    c.pass(jobs::now() + 5, false);
    assert_eq!(c.hub.latest(&head(3)), Some(Mark::Waiting));
}

#[test]
fn a_dry_run_or_one_prs_pass_doesnt_step() {
    let c = train_repo();
    c.pass(jobs::now(), true);
    // A real pass joins, and only the full one steps.
    let mut store = c.store.borrow_mut();
    let pass = Pass {
        config: &c.config,
        policy: &c.policy,
        root: c.dir.path(),
        launcher: &c.deferred,
        now: jobs::now(),
        dry_run: false,
        ledger: None,
    };
    pass.run(&c.hub, &repo(), Some(3), Some(&mut store))
        .unwrap();
    drop(store);
    assert_eq!(joined(&c), 1);
    assert!(in_flight(&c).is_none());
    assert_eq!(c.hub.merges(REPO), []);
}

#[test]
fn a_pr_in_the_train_that_wasnt_seen_to_stops_the_step() {
    let c = train_repo();
    let (id, commit) = seated_and_gating(&c);
    gate(&c, &commit, "success");
    c.hub.label(REPO, 3, &[]);
    c.hub.fail(Call::FlowStage);
    let reports = c.pass(jobs::now() + 1, false);
    assert!(reports[0].error.is_some());
    // Its gate is green, but nothing read it: the train wasn't stepped.
    assert_eq!(state(&c, id), State::Gating);
    assert_eq!(c.hub.count(Call::Land), 0);
}

#[test]
fn a_pause_written_after_the_trains_prs_were_decided_keeps_the_step_off() {
    let c = train_repo();
    let (id, commit) = seated_and_gating(&c);
    gate(&c, &commit, "success");
    // Another PR, decided after the seated one: the pause comes as it's
    // labelled, once the seated PR's decision went through.
    super::flow_pass_slots::another(&c, 5);
    let root = c.dir.path().to_path_buf();
    c.hub.race(On::from(Call::FlowStage).pr(5), move |_| {
        let paused = Pause {
            scope: Scope::Repository,
            reason: "while the pass ran".into(),
            at: 0,
        };
        pause::pause(&root, &repo(), &paused).unwrap();
    });
    let reports = c.pass(jobs::now() + 1, false);
    assert_eq!((reports[0].pr, &reports[0].error), (3, &None));
    assert_eq!(state(&c, id), State::Gating);
    assert_eq!(c.hub.count(Call::Land), 0);
}

#[test]
fn a_train_with_nothing_required_fails_its_step_on_its_prs() {
    let c = train_repo();
    c.pass(jobs::now(), false);
    let mut c = c;
    c.config.evidence.as_mut().unwrap().require.clear();
    let reports = c.pass(jobs::now() + 1, false);
    let error = reports[0].error.as_deref().unwrap_or_default();
    assert!(error.starts_with("stepping the train"), "{error}");
    assert_eq!(c.hub.count(Call::Land), 0);
}

/// A seated PR whose GitHub test merge stays on the old trunk as trunk
/// moves on to one with what it does, and the step that finds its merge
/// empty there.
fn held_empty_on_trunk_behind_a_stale_test_merge(c: &Case) {
    // Joined, and not stepped yet.
    let mut store = c.store.borrow_mut();
    let pass = Pass {
        config: &c.config,
        policy: &c.policy,
        root: c.dir.path(),
        launcher: &c.deferred,
        now: jobs::now(),
        dry_run: false,
        ledger: None,
    };
    pass.run(&c.hub, &repo(), Some(3), Some(&mut store))
        .unwrap();
    drop(store);
    assert_eq!(joined(c), 1);
    let merge = crate::api::Source::pull(&c.hub, REPO, 3)
        .unwrap()
        .merge_commit_sha
        .unwrap();
    c.hub.edit_pull(REPO, 3, |p| {
        p["merge_commit_sha"] = serde_json::json!(merge)
    });
    let tip = c.hub.branch_at(REPO, "main").unwrap();
    let trunk = c.hub.next_sha();
    c.hub.change(&trunk, &tip, &head(3));
    c.hub.set_branch(REPO, "main", &trunk);
    // Seated, it keeps its seat; the step finds its merge empty on trunk.
    c.pass(jobs::now() + 1, false);
    assert_eq!(joined(c), 0);
    assert!(in_flight(c).is_none());
}

#[test]
fn a_pr_its_train_found_empty_on_trunk_closes_while_githubs_test_merge_is_stale() {
    // Conary#487: GitHub's test merge of a seated head goes stale as trunk
    // moves, and stays so until the head does. The train's candidate merged
    // it onto trunk to no effect, and that, not the stale preview, says its
    // changes landed.
    let c = train_repo();
    held_empty_on_trunk_behind_a_stale_test_merge(&c);
    let reports = c.pass(jobs::now() + 2, false);
    assert_eq!(reports[0].error, None);
    let next = reports[0].next.as_ref().unwrap();
    assert_eq!(next.step, Step::CloseAlreadyLanded, "{next:?}");
    assert_eq!(c.hub.pull_json(REPO, 3)["state"], "closed");
    assert_eq!(c.hub.pull_json(REPO, 3)["merged"], false);
    assert_eq!(c.hub.count(Call::Land), 0);
}

/// The `n`th call of `call` (1-indexed) fails, and only it.
fn fail_nth(h: &crate::sim::Hub, call: Call, n: usize) {
    assert!(n >= 1);
    if n == 1 {
        h.fail(call);
        h.race(call, move |h| h.race(call, move |h| h.heal(call)));
    } else if n == 2 {
        h.race(call, move |h| {
            h.race(call, move |h| {
                h.fail(call);
                h.race(call, move |h| h.heal(call));
            });
        });
    } else {
        h.race(call, move |h| fail_nth(h, call, n - 1));
    }
}

/// A PR in a gating candidate whose next read fails or stops short stays in
/// the train and in its candidate (never `LeaveTrain` and never `Broken`),
/// and the candidate still lands once GitHub answers and its gate passes
/// (FieldmouseWorks/Conary#675).
#[test]
fn a_failed_read_leaves_a_pr_in_its_gating_candidate_and_it_still_lands() {
    type Arm = fn(&Case, &str);
    type Heal = fn(&Case);
    let scenarios: &[(&str, Arm, Heal, u64)] = &[
        // Required read fails inside `read()` (`Pass::stopped`).
        (
            "read FlowSnapshot",
            |c, _| c.hub.fail(Call::FlowSnapshot),
            |c| c.hub.heal(Call::FlowSnapshot),
            2,
        ),
        (
            "read Statuses",
            |c, _| c.hub.fail(Call::Statuses),
            |c| c.hub.heal(Call::Statuses),
            2,
        ),
        (
            "read CheckRuns",
            |c, _| c.hub.fail(Call::CheckRuns),
            |c| c.hub.heal(Call::CheckRuns),
            2,
        ),
        // Read succeeds in `read()` then fails during `scope::current` (`Withdrawn`).
        // Call counts per pass: #1 occupancy, #2 decision `read()`, #3 `evidence::authorize`, #4 `scope::current`.
        (
            "scope FlowSnapshot",
            |c, _| fail_nth(&c.hub, Call::FlowSnapshot, 4),
            |c| c.hub.heal(Call::FlowSnapshot),
            2,
        ),
        (
            "scope Statuses",
            // #1 cleanup, #2 occupancy, #3 read(), #4 classify, #5 evidence::authorize,
            // #6 execute::act status check, #7 scope::current.
            |c, _| fail_nth(&c.hub, Call::Statuses, 7),
            |c| c.hub.heal(Call::Statuses),
            2,
        ),
        // Go-on-past / truncated reads in `read()`.
        (
            "commits compare",
            |c, _| c.hub.fail(Call::CompareCommits),
            |c| c.hub.heal(Call::CompareCommits),
            2,
        ),
        // A snapshot cut short for its size may be cut the same way every
        // time, so it takes the PR out rather than stall the train
        // (Conary#678): `flow_train_seats` holds it.
        (
            "unsuited check run",
            |c, _| {
                c.hub.stale(Call::FlowSnapshot);
                c.hub.check_run(&head(3), "late", "success", None);
            },
            |c| c.hub.fresh(Call::FlowSnapshot),
            2,
        ),
        // Evidence lookup fails (`CantTell`) on the pass where the candidate's gate passes.
        (
            "evidence CantTell while gate passes",
            |c, commit| {
                gate(c, commit, "success");
                fail_nth(&c.hub, Call::FlowSnapshot, 3);
            },
            |c| c.hub.heal(Call::FlowSnapshot),
            2,
        ),
        // Transient `FlowStage` failure triggers `Step::Retry` on the next pass.
        (
            "FlowStage retry",
            |c, _| {
                c.hub.label(REPO, 3, &[]);
                c.hub.fail(Call::FlowStage);
            },
            |c| c.hub.heal(Call::FlowStage),
            120,
        ),
    ];

    let mut failed = Vec::new();
    for &(name, arm, heal, settle_at) in scenarios {
        let outcome = std::panic::catch_unwind(|| {
            let c = train_repo();
            let (id, commit) = seated_and_gating(&c);
            let now = jobs::now();
            arm(&c, &commit);
            let r1 = c.pass(now + 1, false);
            assert!(
                r1[0].error.is_some()
                    || r1[0].next.as_ref().is_some_and(|n| !n.degraded.is_empty()),
                "{name}: fault did not fire on pass 1: {r1:?}"
            );
            if name.starts_with("scope ") {
                assert!(
                    r1[0]
                        .error
                        .as_deref()
                        .is_some_and(|e| e.contains("before permission was used")),
                    "{name}: expected Withdrawn on pass 1: {r1:?}"
                );
            }
            assert_eq!(joined(&c), 1, "{name}: left train on pass 1: {r1:?}");
            assert_eq!(
                state(&c, id),
                State::Gating,
                "{name}: candidate state on pass 1"
            );
            heal(&c);
            // A pass right after healing must not leave the train or break the candidate.
            let r2 = c.pass(now + 2, false);
            if c.hub.merged(REPO, 3).is_none() {
                assert_eq!(joined(&c), 1, "{name}: left train on pass 2: {r2:?}");
                assert!(
                    matches!(state(&c, id), State::Gating | State::Green),
                    "{name}: candidate broke on pass 2: {:?}",
                    state(&c, id)
                );
                gate(&c, &commit, "success");
                c.pass(now + settle_at, false);
            }
            assert!(
                matches!(state(&c, id), State::Finished { .. }),
                "{name}: candidate did not finish: {:?}",
                state(&c, id)
            );
            assert!(c.hub.merged(REPO, 3).is_some(), "{name}: PR did not land");
        });
        if let Err(err) = outcome {
            let msg = err
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| err.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .unwrap_or_else(|| "panic".into());
            failed.push(format!("{name}: {msg}"));
        }
    }
    assert!(
        failed.is_empty(),
        "scenarios failed:\n{}",
        failed.join("\n")
    );
}

#[test]
fn an_empty_merge_on_a_trunk_since_moved_closes_nothing() {
    // Trunk moved past the commit the train found it empty on, unseen by
    // the ledger: what's on trunk now is not what it was found empty on.
    let c = train_repo();
    held_empty_on_trunk_behind_a_stale_test_merge(&c);
    let tip = c.hub.branch_at(REPO, "main").unwrap();
    let later = c.hub.add(&tip, "later");
    c.hub.set_branch(REPO, "main", &later);
    let reports = c.pass(jobs::now() + 2, false);
    let next = reports[0].next.as_ref().unwrap();
    assert_ne!(next.step, Step::CloseAlreadyLanded, "{next:?}");
    assert_eq!(c.hub.pull_json(REPO, 3)["state"], "open");
}

#[test]
fn a_dependency_update_its_train_found_empty_on_trunk_closes() {
    // Conary#589: lock file maintenance brought its bump onto trunk first,
    // and its bot didn't run again to close it.
    let c = train_repo();
    c.hub.edit_pull(REPO, 3, |p| {
        p["head"]["ref"] = serde_json::json!("renovate/dependencies")
    });
    held_empty_on_trunk_behind_a_stale_test_merge(&c);
    let reports = c.pass(jobs::now() + 2, false);
    assert_eq!(reports[0].error, None);
    let next = reports[0].next.as_ref().unwrap();
    assert_eq!(next.step, Step::CloseAlreadyLanded, "{next:?}");
    assert_eq!(c.hub.pull_json(REPO, 3)["state"], "closed");
    assert_eq!(c.hub.count(Call::Land), 0);
}
