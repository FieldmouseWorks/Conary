//! A proof's deadline is sized from its recipes' own history, never above
//! `proof_timeout` (`docs/flow.md`, "Deadlines").
use super::flow_pass_case::{Case, REPO, example};
use super::flow_pass_slots::work;
use super::head;
use crate::flow::durations::{self, Durations, FLOOR, MARGIN, Run, Sized, Source};
use crate::flow::jobs::{self, Completion, Purpose, Work};
use crate::flow::*;
use conary_core::plugin::{self, Verdict};
use serde_json::json;

/// Three hours, as FP12's scenario configures.
const TIMEOUT: u64 = 10_800;
/// About how long the recipe's runs take: ten minutes.
const RUN: u64 = 600;

/// PR 3, reviewed clean on a green head, its `machine` check pending: a
/// program the proof plugin runs, with one proof slot.
fn case() -> Case {
    let mut c = Case::new();
    c.config.settings.proof_slots = Some(1);
    c.config.settings.proof_timeout = TIMEOUT;
    c.config.settings.proofs.insert("machine".into(), recipe());
    c.config.plugins.proof = Some(example());
    c.clean_review();
    pending(&c, &head(3));
    c
}
fn recipe() -> Recipe {
    Recipe::Run(vec!["check".into()])
}
fn pending(c: &Case, sha: &str) {
    c.hub
        .post_status(sha, json!({"context":"machine","state":"pending"}));
}
/// PR 3 moves to `sha`, green but for its pending `machine` check.
fn push(c: &Case, sha: &str) {
    c.hub.push(REPO, 3, sha);
    c.hub.refresh_flow(REPO, 3);
    c.good_ci(sha);
    c.clean_review();
    pending(c, sha);
}
fn proofs(c: &Case) -> Vec<Work> {
    work(c, 3, |p| matches!(p, Purpose::Proof))
}
/// Real passes from `t`, each preparation answered ready and needing a
/// slot, until PR 3 has started `n` proofs: the last of them.
fn start(c: &Case, t: &mut u64, n: usize) -> Work {
    for _ in 0..20 {
        c.prepared(true, None);
        let next = c.pass(*t, false)[0].next.clone().unwrap();
        if let Some(proof) = proofs(c).get(n - 1) {
            return proof.clone();
        }
        *t = next.wait_until.filter(|w| *w > *t).unwrap_or(*t + 60);
    }
    panic!("proof {n} never started: {:?}", proofs(c));
}
/// The proof plugin answers `work` `after` seconds from its start, its
/// `machine` check with `verdict`.
fn answer(c: &Case, work: &Work, verdict: Verdict, after: u64) {
    answer_waited(c, work, verdict, after, 0);
}
/// The proof plugin answers `work` `after` seconds from its start, having
/// spent `waited` of those seconds queued for a machine slot.
fn answer_waited(c: &Case, work: &Work, verdict: Verdict, after: u64, waited: u64) {
    c.deferred.0.borrow_mut().retain(|p| *p != work.path);
    let completion = Completion {
        at: work.job.started + after,
        waited,
        result: Some(Ok(plugin::Response {
            contract: plugin::CONTRACT.into(),
            by: plugin::Identity {
                engine: "fixture".into(),
                session: None,
            },
            execution: None,
            answer: plugin::Answer::Proof {
                results: vec![plugin::CheckResult {
                    check: "machine".into(),
                    verdict,
                    why: "ran".into(),
                }],
                head: Some(work.job.revision.head.clone()),
            },
        })),
    };
    std::fs::write(
        work.path.with_extension("answer"),
        serde_json::to_vec(&completion).unwrap(),
    )
    .unwrap();
}
/// Writes `work`'s machine-slot wait file as the worker does on transitions.
fn set_wait(work: &Work, wait: &jobs::Wait) {
    std::fs::write(
        work.path.with_extension("wait"),
        serde_json::to_vec(wait).unwrap(),
    )
    .unwrap();
}
/// The repository's timed proofs file.
fn file(c: &Case) -> std::path::PathBuf {
    durations::path(&crate::flow::persist::dir(
        c.dir.path(),
        &REPO.parse().unwrap(),
    ))
}
/// A run of the `machine` recipe that held a slot and took `seconds`.
fn timed(seconds: u64) -> Durations {
    Durations {
        runs: vec![Run {
            recipes: [("machine".to_string(), recipe())].into(),
            slot: true,
            job: "earlier".into(),
            seconds,
            at: 1,
        }],
    }
}
fn seed(c: &Case, durations: &Durations) {
    std::fs::create_dir_all(file(c).parent().unwrap()).unwrap();
    std::fs::write(file(c), serde_json::to_vec(durations).unwrap()).unwrap();
}

/// FP12's regression scenario: a recipe whose runs take about ten minutes,
/// with `proof_timeout` three hours. Its first proof, with no history, has
/// the configured deadline. Once one has passed in ten minutes, a hung
/// proof is cut at twice that, not after three hours.
#[test]
fn a_hung_proof_is_cut_at_its_history_sized_deadline() {
    let c = case();
    let mut t = jobs::now();
    let first = start(&c, &mut t, 1);
    assert_eq!(first.deadline, first.job.started + TIMEOUT, "{first:?}");
    answer(&c, &first, Verdict::Pass, RUN);
    t = first.job.started + RUN;
    c.pass(t, false);
    push(&c, &head(4));
    let hung = start(&c, &mut t, 2);
    assert_eq!(hung.deadline, hung.job.started + 2 * RUN, "{hung:?}");
    // Its passes wake by that deadline, and the one after it cuts it.
    let answered = hung.path.with_extension("answer");
    while !answered.exists() {
        let next = c.pass(t, false)[0].next.clone().unwrap();
        let wake = next.wait_until.filter(|w| *w > t).unwrap_or(t + 60);
        assert!(wake <= hung.deadline + 300, "{next:?}");
        t = wake;
    }
    let cut: Completion =
        serde_json::from_slice(&std::fs::read(hung.path.with_extension("answer")).unwrap())
            .unwrap();
    assert!(matches!(cut.result, Some(Err(_))), "{cut:?}");
    assert!(cut.at < hung.job.started + TIMEOUT, "{cut:?}");
}

/// Next shows the deadline a proof starts with, and the one a running
/// proof has, and where each came from; a dry pass the same.
#[test]
fn next_shows_the_deadline_and_where_it_came_from() {
    let c = case();
    let mut t = jobs::now();
    // The pass that decides to prove says what deadline it'll have.
    c.pass(t, false);
    c.prepared(true, None);
    t += 1;
    let prove = c.pass(t, true)[0].next.clone().unwrap();
    assert_eq!(prove.step, Step::Prove, "{prove:?}");
    assert_eq!(prove.deadline, Some(Sized::configured(TIMEOUT)));
    let first = start(&c, &mut t, 1);
    answer(&c, &first, Verdict::Pass, RUN);
    t = first.job.started + RUN;
    c.pass(t, false);
    push(&c, &head(4));
    let second = start(&c, &mut t, 2);
    let sized = Sized {
        seconds: MARGIN * RUN,
        from: Source::History {
            runs: 1,
            longest: RUN,
        },
    };
    assert_eq!(second.sized, Some(sized.clone()));
    let running = c.pass(t, false)[0].next.clone().unwrap();
    assert_eq!(running.deadline, Some(sized.clone()), "{running:?}");
    let dry = c.pass(t, true)[0].next.clone().unwrap();
    assert_eq!(dry.deadline, running.deadline);
    // A restart reads the same history from the flow's records.
    let saved: Durations = serde_json::from_slice(&std::fs::read(file(&c)).unwrap()).unwrap();
    assert_eq!(saved.runs.len(), 1, "{saved:?}");
    assert_eq!(saved.runs[0].job, first.job.id);
    assert_eq!(saved.runs[0].seconds, RUN);
}

/// History never sizes a deadline below the floor or above
/// `proof_timeout`.
#[test]
fn a_sized_deadline_stays_between_the_floor_and_the_configured_one() {
    for (seconds, deadline) in [(60, FLOOR), (6_000, TIMEOUT)] {
        let c = case();
        seed(&c, &timed(seconds));
        let mut t = jobs::now();
        let proof = start(&c, &mut t, 1);
        assert_eq!(proof.deadline, proof.job.started + deadline, "{seconds}");
        assert_eq!(
            proof.sized.unwrap().from,
            Source::History {
                runs: 1,
                longest: seconds
            }
        );
    }
}

/// Only a proof whose checks all passed is timed: one that failed may have
/// stopped early.
#[test]
fn a_failed_proof_isnt_timed() {
    let c = case();
    let mut t = jobs::now();
    let first = start(&c, &mut t, 1);
    answer(&c, &first, Verdict::Fail, 60);
    t = first.job.started + 60;
    c.pass(t, false);
    push(&c, &head(4));
    let second = start(&c, &mut t, 2);
    assert_eq!(second.deadline, second.job.started + TIMEOUT);
    assert_eq!(second.sized, Some(Sized::configured(TIMEOUT)));
}

/// Recipes held another way, or another recipe, have no history of their
/// own: the configured deadline.
#[test]
fn another_recipe_or_slot_has_no_history() {
    let mut other = timed(RUN);
    other.runs[0].slot = false;
    let mut changed = timed(RUN);
    changed.runs[0].recipes = [("machine".to_string(), Recipe::Run(vec!["other".into()]))].into();
    for durations in [other, changed] {
        let c = case();
        seed(&c, &durations);
        let mut t = jobs::now();
        let proof = start(&c, &mut t, 1);
        assert_eq!(
            proof.sized,
            Some(Sized::configured(TIMEOUT)),
            "{durations:?}"
        );
    }
}

/// A proof cut at its sized deadline is retried with the configured one:
/// history said too little for it, and a second deadline on its tree is a
/// stall (FP6).
#[test]
fn a_retry_after_a_sized_deadline_gets_the_configured_one() {
    let c = case();
    seed(&c, &timed(RUN));
    let mut t = jobs::now();
    let hung = start(&c, &mut t, 1);
    assert_eq!(hung.deadline, hung.job.started + MARGIN * RUN);
    let retry = start(&c, &mut t, 2);
    assert_eq!(
        retry.sized,
        Some(Sized {
            seconds: TIMEOUT,
            from: Source::Reached
        })
    );
    assert_eq!(retry.deadline, retry.job.started + TIMEOUT);
}

/// Timed proofs that don't read are never taken as no history: no proof
/// starts, and the PR says why, a dry pass the same.
#[test]
fn durations_that_dont_read_start_no_proof() {
    let c = case();
    std::fs::create_dir_all(file(&c).parent().unwrap()).unwrap();
    std::fs::write(file(&c), b"{not json").unwrap();
    let mut t = jobs::now();
    c.pass(t, false);
    c.prepared(true, None);
    t += 1;
    let next = c.pass(t, false)[0].next.clone().unwrap();
    assert_eq!(next.step, Step::Wait { until: None }, "{next:?}");
    assert!(
        next.description
            .starts_with("Can't read the proofs' durations"),
        "{next:?}"
    );
    assert!(proofs(&c).is_empty());
    assert!(
        next.degraded.iter().any(|d| d.what
            == Degraded::Read {
                read: Reading::Durations
            }),
        "{next:?}"
    );
    let dry = c.pass(t, true)[0].next.clone().unwrap();
    assert_eq!(dry.description, next.description);
    // Nothing writes over them.
    assert_eq!(std::fs::read(file(&c)).unwrap(), b"{not json");
}

/// Issue #674: a proof whose worker reports waiting for a machine slot for
/// longer than its sized deadline, then runs and passes within it, is not
/// lost and is timed from when it ran. Also covers waiting after initial
/// evaluation (the 2026-11-29 failure mode).
#[test]
fn a_proof_waiting_for_a_machine_slot_is_not_lost_and_is_timed_from_running() {
    let c = case();
    seed(&c, &timed(RUN));
    let mut t = jobs::now();
    let proof = start(&c, &mut t, 1);
    let sized = MARGIN * RUN; // 1200s
    assert_eq!(proof.deadline, proof.job.started + sized);

    // Wait for a machine slot right from start, for 2000s (> 1200s deadline).
    let slot_wait = 2_000;
    set_wait(
        &proof,
        &jobs::Wait {
            waited: 0,
            waiting_since: Some(proof.job.started),
        },
    );
    // Its wake is booked for its wait's cap, `proof_timeout` in all, read
    // two seconds late for the worker's whole-second rounding.
    let cap = proof.job.started + TIMEOUT + 2;
    for at in [
        proof.deadline,
        proof.deadline + 500,
        proof.job.started + slot_wait - 1,
    ] {
        for dry in [true, false] {
            let next = c.pass(at, dry)[0].next.clone().unwrap();
            assert_eq!(next.stage, Stage::Proof, "{next:?}");
            assert_eq!(
                next.step,
                Step::Wait {
                    until: Some(cap + 300)
                },
                "{next:?}"
            );
            assert_eq!(next.wait_until, Some(cap), "{next:?}");
            assert_eq!(next.overdue_at, None, "{next:?}");
            assert_eq!(next.queued, Some(proof.job.started), "{next:?}");
            assert!(
                next.description.contains("waiting for a machine slot"),
                "{next:?}"
            );
        }
        assert!(!proof.path.with_extension("answer").exists());
        assert!(!proof.path.with_extension("cancel").exists());
    }

    // Slot acquired after 2000s: clock resumes with effective deadline +2000s.
    set_wait(
        &proof,
        &jobs::Wait {
            waited: slot_wait,
            waiting_since: None,
        },
    );
    let running = c.pass(proof.job.started + slot_wait + 100, false)[0]
        .next
        .clone()
        .unwrap();
    assert_eq!(running.queued, None, "{running:?}");
    assert_eq!(
        running.wait_until,
        Some(proof.deadline + slot_wait),
        "{running:?}"
    );
    assert!(!proof.path.with_extension("answer").exists());

    // Proof runs for 500s and passes within its 1200s sized deadline.
    let ran_secs = 500;
    answer_waited(&c, &proof, Verdict::Pass, slot_wait + ran_secs, slot_wait);
    t = proof.job.started + slot_wait + ran_secs;
    c.pass(t, false);
    let saved: Durations = serde_json::from_slice(&std::fs::read(file(&c)).unwrap()).unwrap();
    let recorded = saved.runs.iter().find(|r| r.job == proof.job.id).unwrap();
    assert_eq!(recorded.seconds, ran_secs, "{saved:?}");

    // Second scenario: eval 60s, then wait 2000s for a slot, then build 660s.
    push(&c, &head(4));
    let second = start(&c, &mut t, 2);
    assert_eq!(second.deadline, second.job.started + sized);
    let eval_secs = 60;
    let build_secs = 660;
    set_wait(
        &second,
        &jobs::Wait {
            waited: 0,
            waiting_since: Some(second.job.started + eval_secs),
        },
    );
    let queued = c.pass(second.deadline + 1_000, false)[0]
        .next
        .clone()
        .unwrap();
    assert_eq!(queued.queued, Some(second.job.started + eval_secs));
    assert_eq!(queued.overdue_at, None);
    assert!(!second.path.with_extension("answer").exists());

    set_wait(
        &second,
        &jobs::Wait {
            waited: slot_wait,
            waiting_since: None,
        },
    );
    answer_waited(
        &c,
        &second,
        Verdict::Pass,
        eval_secs + slot_wait + build_secs,
        slot_wait,
    );
    t = second.job.started + eval_secs + slot_wait + build_secs;
    c.pass(t, false);
    let saved: Durations = serde_json::from_slice(&std::fs::read(file(&c)).unwrap()).unwrap();
    let recorded = saved.runs.iter().find(|r| r.job == second.job.id).unwrap();
    assert_eq!(recorded.seconds, eval_secs + build_secs, "{saved:?}");
}

/// Waiting for a machine slot pauses the deadline, not disables it: a proof
/// that hangs once it gets the slot is still cut at its effective deadline
/// and retried with `proof_timeout`.
#[test]
fn a_hung_proof_after_a_machine_slot_wait_is_cut_at_its_effective_deadline() {
    let c = case();
    seed(&c, &timed(RUN));
    let mut t = jobs::now();
    let hung = start(&c, &mut t, 1);
    let slot_wait = 2_000;
    set_wait(
        &hung,
        &jobs::Wait {
            waited: slot_wait,
            waiting_since: None,
        },
    );
    let effective = hung.deadline + slot_wait;
    c.pass(effective - 1, false);
    assert!(!hung.path.with_extension("answer").exists());

    c.pass(effective, false);
    let cut: Completion =
        serde_json::from_slice(&std::fs::read(hung.path.with_extension("answer")).unwrap())
            .unwrap();
    assert!(matches!(cut.result, Some(Err(_))), "{cut:?}");
    assert_eq!(cut.at, effective);
    assert_eq!(cut.waited, slot_wait);
    assert!(hung.reached_deadline(&cut));

    t = effective + 1;
    let retry = start(&c, &mut t, 2);
    assert_eq!(
        retry.sized,
        Some(Sized {
            seconds: TIMEOUT,
            from: Source::Reached
        })
    );
}

/// If a launched worker process exits while its `.wait` file still claims it
/// is waiting for a machine slot, the unlocked `.running` file ends the wait
/// so the lost worker still times out instead of hanging forever.
#[test]
fn a_lost_worker_that_exited_while_waiting_still_times_out() {
    let c = case();
    seed(&c, &timed(RUN));
    let mut t = jobs::now();
    let lost = start(&c, &mut t, 1);
    set_wait(
        &lost,
        &jobs::Wait {
            waited: 0,
            waiting_since: Some(lost.job.started),
        },
    );
    // An existing unlocked `.running` file means the launched worker exited.
    std::fs::write(lost.path.with_extension("running"), b"").unwrap();
    c.pass(lost.deadline, false);
    let cut: Completion =
        serde_json::from_slice(&std::fs::read(lost.path.with_extension("answer")).unwrap())
            .unwrap();
    assert!(matches!(cut.result, Some(Err(_))), "{cut:?}");
    assert_eq!(cut.at, lost.deadline);
}

/// A corrupt `.wait` file fails closed through the degraded answer path.
#[test]
fn an_unreadable_wait_file_is_degraded() {
    let c = case();
    seed(&c, &timed(RUN));
    let mut t = jobs::now();
    let proof = start(&c, &mut t, 1);
    std::fs::write(proof.path.with_extension("wait"), b"{not json").unwrap();
    let next = c.pass(proof.deadline, false)[0].next.clone().unwrap();
    assert!(
        next.degraded.iter().any(|d| matches!(
            &d.what,
            Degraded::Answer { job, .. } if job == &proof.job.id
        )),
        "{next:?}"
    );
    assert!(!proof.path.with_extension("answer").exists());
}

/// Issue #679: a wait for a machine slot is free only up to `proof_timeout`
/// in all. A proof whose worker keeps its marker past that is lost at the
/// cap, counted as a deadline its retry is sized from, and its hold on the
/// proof slot and on the stall clock ends there.
#[test]
fn a_proof_waiting_past_its_cap_is_lost_at_the_cap() {
    let c = case();
    seed(&c, &timed(RUN));
    let mut t = jobs::now();
    let stuck = start(&c, &mut t, 1);
    set_wait(
        &stuck,
        &jobs::Wait {
            waited: 0,
            waiting_since: Some(stuck.job.started),
        },
    );
    let cap = stuck.job.started + TIMEOUT;
    // Under the cap the wait costs nothing.
    let queued = c.pass(cap - 1, false)[0].next.clone().unwrap();
    assert_eq!(queued.queued, Some(stuck.job.started), "{queued:?}");
    assert_eq!(queued.overdue_at, None, "{queued:?}");
    assert!(!stuck.path.with_extension("answer").exists());

    // Past it the proof is lost, however long its marker stays.
    let past = c.pass(cap + 60, false)[0].next.clone().unwrap();
    let cut: Completion = serde_json::from_slice(
        &std::fs::read(stuck.path.with_extension("answer"))
            .expect("a proof waiting past its cap must be lost"),
    )
    .unwrap();
    assert!(matches!(cut.result, Some(Err(_))), "{cut:?}");
    assert!((cap..=cap + 2).contains(&cut.at), "{cut:?}");
    assert!(stuck.reached_deadline(&cut), "{cut:?}");
    // It reads as a proof cut at its deadline does, its stall clock
    // running again from the cut.
    assert_eq!(past.queued, None, "{past:?}");
    let other = case();
    seed(&other, &timed(RUN));
    let mut at = jobs::now();
    let hung = start(&other, &mut at, 1);
    let cut_at = other.pass(hung.deadline + 60, false)[0]
        .next
        .clone()
        .unwrap();
    assert!(hung.path.with_extension("answer").exists(), "{cut_at:?}");
    assert_eq!(past.stage, cut_at.stage, "{past:?} {cut_at:?}");
    assert_eq!(past.description, cut_at.description, "{past:?} {cut_at:?}");
    assert_eq!(past.queued, cut_at.queued, "{past:?} {cut_at:?}");
    assert_eq!(
        past.overdue_at.map(|due| due - (cap + 60)),
        cut_at.overdue_at.map(|due| due - (hung.deadline + 60)),
        "{past:?} {cut_at:?}"
    );

    t = cap + 60;
    let retry = start(&c, &mut t, 2);
    assert_eq!(
        retry.sized,
        Some(Sized {
            seconds: TIMEOUT,
            from: Source::Reached
        })
    );
    // A second loss at the cap on the same tree is the stall on its
    // deadlines: overdue at once.
    set_wait(
        &retry,
        &jobs::Wait {
            waited: 0,
            waiting_since: Some(retry.job.started),
        },
    );
    let again = retry.job.started + TIMEOUT + 60;
    let stalled = c.pass(again, false)[0].next.clone().unwrap();
    assert!(retry.path.with_extension("answer").exists(), "{stalled:?}");
    assert_eq!(stalled.queued, None, "{stalled:?}");
    assert!(
        stalled.overdue_at.is_some_and(|due| due <= again),
        "{stalled:?}"
    );
}
