use super::flow_case::Case;
use crate::flow::*;
fn job(c: &Case, id: &str, state: JobState) -> Job {
    Job {
        id: id.into(),
        revision: c.scope(),
        state,
        started: 700,
        repeated: false,
    }
}
/// The head as it stands wants a job of `kind` next.
fn want(c: &mut Case, kind: Kind) {
    match kind {
        Kind::Judge => c.secret(),
        Kind::Findings => c.threads(1),
        Kind::Red => c.ci("failure"),
        Kind::JudgeFailure => c.judge("fail"),
        Kind::Description => c.judge("misdescribed"),
        _ => {
            c.settings
                .proofs
                .insert("proof".into(), Recipe::Run(vec!["run proof".into()]));
            c.programs();
        }
    }
}
/// Whether `step` starts a job of `kind`.
fn starts(kind: Kind, step: &Step) -> bool {
    match kind {
        Kind::Judge => matches!(step, Step::Judge(_)),
        Kind::Proof => *step == Step::Prove,
        _ => *step == Step::HandFix(kind),
    }
}
/// A job of `kind` on the head breaks at `now`: the first look waits a
/// minute to read its answer once more, and the pass 100s on decides.
fn broke(c: &mut Case, kind: Kind, id: &str, now: u64) -> Next {
    c.jobs.insert(kind, job(c, id, JobState::Broken));
    looked(c, now, &format!("{kind:?} {id}"))
}
/// A proof of the recipes the head selects now breaks at `now`, as its
/// record says (no verdicts), and is looked at as [`broke`]'s job is.
fn proof_broke(c: &mut Case, id: &str, now: u64) -> Next {
    let record = ProofRecord {
        job: job(c, id, JobState::Done),
        recipes: crate::flow::selected(&c.facts()),
        verdicts: None,
        note_needed: false,
        sized: crate::flow::durations::Sized::configured(10_800),
        wait: Default::default(),
        runs_out: 700 + 10_800,
    };
    c.proof_data.records.push(record);
    looked(c, now, id)
}
/// A job that ended at `now`: the first look waits a minute to read its
/// answer once more, and the pass 100s on decides.
fn looked(c: &mut Case, now: u64, what: &str) -> Next {
    assert_eq!(
        c.pass(now).step,
        Step::Wait {
            until: Some(now + 60)
        },
        "{what}"
    );
    c.pass(now + 100)
}
/// Two jobs of `kind` break on the head, from `now`: each is one strike,
/// tried again after one minute, then two, with another job. When the
/// third breaks is returned.
fn twice_broken(c: &mut Case, kind: Kind, now: u64) -> u64 {
    struck_twice(c, kind, now, |c, id, now| broke(c, kind, id, now))
}
/// [`twice_broken`], with each job broken by `brk`.
fn struck_twice(
    c: &mut Case,
    kind: Kind,
    mut now: u64,
    brk: impl Fn(&mut Case, &str, u64) -> Next,
) -> u64 {
    for strike in 1..=2u32 {
        let n = brk(c, &format!("broken-{strike}"), now);
        let due = now + 100 + (1 << (strike - 1)) * 60;
        assert_eq!(
            n.step,
            Step::Retry {
                kind: Failure::Lost,
                at: due
            },
            "{kind:?} strike {strike}"
        );
        assert_eq!(c.memory.strikes[&Failure::Lost], strike, "{kind:?}");
        assert!(starts(kind, &c.pass(due).step), "{kind:?} strike {strike}");
        now = due + 100;
    }
    now
}
/// Whether `n` is the stall three broken jobs on a head make: overdue,
/// and no job started.
fn lost(n: &Next) -> bool {
    n.step == Step::Wait { until: None } && n.description.starts_with("Two jobs ended")
}
/// Three jobs of `kind` break on the head, from 8000: the third stops its
/// jobs. When it did is returned.
fn stopped(c: &mut Case, kind: Kind) -> u64 {
    let now = twice_broken(c, kind, 8000);
    let n = broke(c, kind, "broken-3", now);
    assert!(lost(&n), "{kind:?} {n:?}");
    assert_eq!(c.memory.strikes[&Failure::Lost], 3, "{kind:?}");
    now + 100
}
/// The step the head would take at `now` with no strikes against it: what
/// the stop holds back, so a case can't pass for want of reaching it.
fn unstopped(c: &Case, now: u64) -> Next {
    let mut memory = c.memory.clone();
    memory.strikes.clear();
    next(&c.facts(), &memory, now).0
}
/// Every pass at `times` holds the stop, at `stage`, with the head's three
/// strikes counted once each.
fn holds(c: &mut Case, stage: Stage, times: &[u64], what: &str) {
    for &later in times {
        let n = c.pass(later);
        assert!(lost(&n), "{what} at {later}: {n:?}");
        assert_eq!(n.stage, stage, "{what} at {later}");
        assert_eq!(c.memory.strikes[&Failure::Lost], 3, "{what} at {later}");
    }
}
#[test]
fn unanswered_jobs_are_counted_from_observations_not_a_callers_retry_flag() {
    // lost.py:69 / 104: two completed turns with no answer, after a second observation each.
    for kind in [
        Kind::Judge,
        Kind::Findings,
        Kind::Red,
        Kind::Proof,
        Kind::JudgeFailure,
        Kind::Description,
    ] {
        let mut c = Case::new();
        want(&mut c, kind);
        c.jobs.insert(kind, job(&c, "first", JobState::Done));
        assert!(matches!(c.pass(8000).step, Step::Wait { .. }));
        let n = c.pass(8060);
        assert!(!n.description.starts_with("Two jobs ended"), "{n:?}");
        c.jobs.insert(kind, job(&c, "second", JobState::Done));
        assert!(matches!(c.pass(8200).step, Step::Wait { .. }));
        let n = c.pass(8260);
        assert!(n.description.starts_with("Two jobs ended"), "{n:?}");
        assert_eq!(n.overdue_at, Some(8260));
    }
}
#[test]
fn job_wakeups_follow_the_original_deadline_then_poll_quarter_hourly() {
    // lost.py:74: jobTimeout plus five minutes, unaffected by replies on the PR.
    let mut c = Case::new();
    c.secret();
    c.jobs
        .insert(Kind::Judge, job(&c, "judge", JobState::Running));
    assert_eq!(c.view(800).step, Step::Wait { until: Some(4600) });
    c.hub
        .edit_flow(crate::sim::REMI, 3, |s| s.updated_at = 4000);
    assert_eq!(c.view(4100).step, Step::Wait { until: Some(4600) });
    assert_eq!(c.view(4900).step, Step::Wait { until: Some(5800) });
}
#[test]
fn broken_jobs_strike_and_back_off_until_a_turn_finishes() {
    // lost.py:144-198: each crash is one strike, tried again after a backoff;
    // a turn that finishes clears them, so the next crash is the first again.
    let mut c = Case::new();
    want(&mut c, Kind::Proof);
    let now = twice_broken(&mut c, Kind::Proof, 8000);
    let mut finished = job(&c, "finished-turn", JobState::Done);
    finished.started = now;
    c.jobs.insert(Kind::Proof, finished);
    c.pass(now);
    assert!(starts(Kind::Proof, &c.pass(now + 100).step));
    assert!(!c.memory.strikes.contains_key(&Failure::Lost));
    assert_eq!(c.memory.lost_at, None);
    let n = broke(&mut c, Kind::Proof, "broken-after-turn", now + 200);
    assert_eq!(
        n.step,
        Step::Retry {
            kind: Failure::Lost,
            at: now + 300 + 60
        }
    );
    assert_eq!(c.memory.strikes[&Failure::Lost], 1);
}

#[test]
fn a_third_broken_job_on_a_head_stalls_and_no_fourth_is_started() {
    // Three strikes fail the flow's status (`state`): the third crash on a
    // head stops its jobs, overdue at once, where they used to start forever.
    for kind in [Kind::Judge, Kind::JudgeFailure, Kind::Proof] {
        let mut c = Case::new();
        want(&mut c, kind);
        let now = twice_broken(&mut c, kind, 8000);
        let n = broke(&mut c, kind, "broken-3", now);
        assert_eq!(n.step, Step::Wait { until: None }, "{kind:?}");
        assert!(n.description.starts_with("Two jobs ended"), "{n:?}");
        assert_eq!(n.overdue_at, Some(now + 100), "{kind:?}");
        assert_eq!(c.memory.strikes[&Failure::Lost], 3, "{kind:?}");
        // Neither the third's backoff running out nor a day on starts a
        // fourth, or counts the third again.
        for later in [now + 101, now + 100 + 240, now + 3700, now + 86500] {
            let n = c.pass(later);
            assert_eq!(n.step, Step::Wait { until: None }, "{kind:?} at {later}");
            assert!(n.description.starts_with("Two jobs ended"), "{n:?}");
            assert_eq!(n.overdue_at, Some(now + 100), "{kind:?} at {later}");
            assert_eq!(c.memory.strikes[&Failure::Lost], 3, "{kind:?} at {later}");
        }
    }
}

#[test]
fn a_push_clears_the_broken_jobs_strikes_and_starts_work_again() {
    // Strikes are the head's (`state`): a new head is worked afresh.
    for kind in [Kind::Judge, Kind::JudgeFailure, Kind::Proof] {
        let mut c = Case::new();
        want(&mut c, kind);
        let now = twice_broken(&mut c, kind, 8000);
        let n = broke(&mut c, kind, "broken-3", now);
        assert_eq!(n.step, Step::Wait { until: None }, "{kind:?}");
        c.push("fixed");
        c.review("reviewer", Verdict::Clean, now + 200);
        want(&mut c, kind);
        let n = c.pass(now + 200);
        assert!(starts(kind, &n.step), "{kind:?} {n:?}");
        assert!(!c.memory.strikes.contains_key(&Failure::Lost), "{kind:?}");
        let n = broke(&mut c, kind, "broken-on-new-head", now + 300);
        assert_eq!(
            n.step,
            Step::Retry {
                kind: Failure::Lost,
                at: now + 400 + 60
            },
            "{kind:?}"
        );
        assert_eq!(c.memory.strikes[&Failure::Lost], 1, "{kind:?}");
    }
}

/// Whether `step` starts a job of any kind, or a proof's preparation.
fn starts_any(step: &Step) -> bool {
    matches!(
        step,
        Step::Judge(_) | Step::HandFix(_) | Step::Prove | Step::Prepare
    )
}

#[test]
fn a_stopped_head_starts_nothing_once_its_description_changes() {
    // An edit keeps the head, and so its strikes: the broken jobs, of an
    // earlier revision now, still stop every job on it.
    for kind in [Kind::Judge, Kind::JudgeFailure, Kind::Proof] {
        let mut c = Case::new();
        want(&mut c, kind);
        let at = stopped(&mut c, kind);
        c.description("Edited after the third job broke", at);
        let later = [at + 3700, at + 86_500];
        let n = unstopped(&c, later[0]);
        assert!(starts_any(&n.step), "{kind:?} {n:?}");
        for &t in &later {
            let n = c.pass(t);
            assert!(lost(&n), "{kind:?} at {t}: {n:?}");
            assert_eq!(c.memory.strikes[&Failure::Lost], 3, "{kind:?} at {t}");
        }
    }
}

#[test]
fn a_stopped_head_starts_no_job_of_another_kind() {
    // The strikes are the head's, not a kind's: three broken judges stop a
    // fix for red CI or new findings too, whether or not a fix job answered
    // on the revision before. Its stall still goes to the stuck role.
    for (kind, answered) in [
        (Kind::Red, false),
        (Kind::Findings, false),
        (Kind::Findings, true),
    ] {
        let what = format!("{kind:?}, answered before: {answered}");
        let mut c = Case::new();
        want(&mut c, Kind::Judge);
        let at = stopped(&mut c, Kind::Judge);
        if answered {
            c.jobs.insert(kind, job(&c, "answered", JobState::Answered));
        }
        want(&mut c, kind);
        let later = [at + 3700, at + 86_500];
        let n = unstopped(&c, later[0]);
        assert!(starts(kind, &n.step), "{what}: {n:?}");
        holds(&mut c, Stage::Fix, &later, &what);
        c.stuck_role = true;
        let n = c.pass(later[1] + 1);
        assert!(
            matches!(n.step, Step::Stuck(Stuck::Stall, _)),
            "{what}: {n:?}"
        );
    }
}

#[test]
fn a_stopped_head_prepares_proves_and_queues_for_no_proof() {
    // The proof is decided before the judge: a head three broken judges
    // stopped neither prepares its proof, nor waits to prepare it again
    // after a failed or unready preparation, nor takes a place in the
    // slots' queue, nor waits to read the proofs' durations, nor proves.
    // Every one of them is the stop's own wait, overdue at once.
    let unready = Readiness {
        ready: false,
        slot: true,
        why: "the cache is cold".into(),
    };
    for what in [
        "prepare",
        "prepare again after a failure",
        "prepare again when unready",
        "slot",
        "durations",
        "prove",
    ] {
        let mut c = Case::new();
        want(&mut c, Kind::Judge);
        let at = stopped(&mut c, Kind::Judge);
        want(&mut c, Kind::Proof);
        match what {
            "prepare" => c.readiness = None,
            "prepare again after a failure" => {
                c.readiness = None;
                c.prepared(None, Some(at));
            }
            "prepare again when unready" => {
                c.readiness = None;
                c.prepared(Some(unready.clone()), Some(at));
            }
            "slot" => {
                c.settings.proof_slots = Some(1);
                c.hub.pr(crate::sim::REMI, 4, &super::head(4));
                let other = job(&c, "other-pr-proof", JobState::Running);
                c.proof_data.live.push(ProofHolder {
                    number: 4,
                    job: other,
                });
            }
            "durations" => c.proof_data.unread = Some("timings.json is unreadable".into()),
            _ => {}
        }
        // What each would do with no strikes: what the stop holds back.
        let n = unstopped(&c, at + 10);
        let held = match what {
            "prepare" => n.step == Step::Prepare,
            "slot" => n.stage == Stage::ProofSlot,
            "durations" => n
                .description
                .starts_with("Can't read the proofs' durations"),
            "prove" => n.step == Step::Prove,
            _ => {
                n.step
                    == Step::Wait {
                        until: Some(at + 900),
                    }
            }
        };
        assert!(held, "{what}: {n:?}");
        holds(&mut c, Stage::Proof, &[at + 10, at + 3700], what);
    }
}

#[test]
fn a_stopped_head_still_waits_on_its_live_preparation() {
    // What runs is still waited on: a preparation started before the stop
    // is watched to its end. Once it answers, nothing proves.
    let mut c = Case::new();
    want(&mut c, Kind::Judge);
    let at = stopped(&mut c, Kind::Judge);
    want(&mut c, Kind::Proof);
    c.readiness = None;
    c.prepared(None, None);
    let n = c.pass(at + 10);
    assert_eq!(
        n.step,
        Step::Wait {
            until: Some(600 + c.settings.proof_timeout + 300)
        },
        "{n:?}"
    );
    assert!(
        n.description.starts_with("Preparing the proof's inputs"),
        "{n:?}"
    );
    c.proof_data.prepared.clear();
    c.ready(true);
    assert_eq!(unstopped(&c, at + 20).step, Step::Prove);
    holds(&mut c, Stage::Proof, &[at + 20, at + 3700], "prepared");
}

#[test]
fn a_stopped_head_still_waits_on_its_live_proof() {
    // A proof that started before the stop runs to its deadline, waited on
    // as it always is.
    let mut c = Case::new();
    want(&mut c, Kind::Judge);
    let at = stopped(&mut c, Kind::Judge);
    want(&mut c, Kind::Proof);
    let mut record = ProofRecord {
        job: job(&c, "live-proof", JobState::Running),
        recipes: crate::flow::selected(&c.facts()),
        verdicts: None,
        note_needed: false,
        sized: crate::flow::durations::Sized::configured(10_800),
        wait: Default::default(),
        runs_out: 700 + 10_800,
    };
    record.job.started = 700;
    c.proof_data.records.push(record);
    let n = c.pass(at + 10);
    assert_eq!(n.stage, Stage::Proof, "{n:?}");
    assert_eq!(
        n.step,
        Step::Wait {
            until: Some(700 + 10_800 + 300)
        },
        "{n:?}"
    );
    assert!(
        n.description.starts_with("Machine proof is still running"),
        "{n:?}"
    );
    assert_eq!(c.memory.strikes[&Failure::Lost], 3);
}

/// A preparation of `recipes` on the head, started at `at` and running.
fn preparing(c: &mut Case, id: &str, recipes: std::collections::BTreeMap<String, Recipe>, at: u64) {
    let mut job = job(c, id, JobState::Running);
    job.started = at;
    c.proof_data.prepared.push(Preparation {
        job,
        recipes,
        ended: None,
        answer: None,
        wait: Default::default(),
        runs_out: at + c.settings.proof_timeout,
    });
}

#[test]
fn a_stopped_head_waits_on_a_live_preparation_past_a_broader_broken_proof() {
    // A proof of checks a and b posts a and breaks: one strike, and b's
    // preparation starts once its backoff runs out. Two fixes break while it
    // runs, stopping the head. The broken proof, of a superset of what's
    // left to prove, still matches b, but sets no live preparation aside:
    // it's waited on to its deadline, and the stop with it.
    let mut c = Case::new();
    c.settings.proofs = std::collections::BTreeMap::from([
        ("a".into(), Recipe::Run(vec!["run a".into()])),
        ("b".into(), Recipe::Run(vec!["run b".into()])),
    ]);
    c.programs();
    let n = proof_broke(&mut c, "proof-ab", 8000);
    assert_eq!(
        n.step,
        Step::Retry {
            kind: Failure::Lost,
            at: 8160
        }
    );
    c.produce("a", Some("success"));
    c.readiness = None;
    let b = crate::flow::selected(&c.facts());
    assert_eq!(b.keys().collect::<Vec<_>>(), ["b"]);
    assert_eq!(c.pass(8160).step, Step::Prepare);
    preparing(&mut c, "prepare-b", b, 8160);
    let until = Some(8160 + c.settings.proof_timeout + 300);
    assert_eq!(c.pass(8200).step, Step::Wait { until });
    // Strikes two and three: two findings fixes break.
    want(&mut c, Kind::Findings);
    let n = broke(&mut c, Kind::Findings, "findings-1", 8300);
    assert_eq!(
        n.step,
        Step::Retry {
            kind: Failure::Lost,
            at: 8520
        }
    );
    assert!(starts(Kind::Findings, &c.pass(8520).step));
    let n = broke(&mut c, Kind::Findings, "findings-2", 8620);
    assert!(lost(&n), "{n:?}");
    assert_eq!(c.memory.strikes[&Failure::Lost], 3);
    c.threads(0);
    for later in [8800, 9800] {
        let n = c.pass(later);
        assert_eq!(n.stage, Stage::Proof, "at {later}: {n:?}");
        assert_eq!(n.step, Step::Wait { until }, "at {later}: {n:?}");
        assert!(
            n.description.starts_with("Preparing the proof's inputs"),
            "at {later}: {n:?}"
        );
        assert_eq!(c.memory.strikes[&Failure::Lost], 3, "at {later}");
    }
    // Once b's preparation answers ready, nothing proves: the stop holds.
    let prepared = c.proof_data.prepared.last_mut().unwrap();
    prepared.job.state = JobState::Done;
    prepared.ended = Some(9850);
    prepared.answer = Some(Readiness {
        ready: true,
        slot: true,
        why: "inputs built".into(),
    });
    assert_eq!(unstopped(&c, 9900).step, Step::Prove);
    holds(&mut c, Stage::Proof, &[9900], "prepared");
}

#[test]
fn a_stopped_head_waits_on_a_live_preparation_past_a_broken_proof_job() {
    // A broken proof job, with no record of its own, sets no live
    // preparation aside either.
    let mut c = Case::new();
    want(&mut c, Kind::Judge);
    let at = stopped(&mut c, Kind::Judge);
    want(&mut c, Kind::Proof);
    c.readiness = None;
    c.jobs
        .insert(Kind::Proof, job(&c, "broken-proof", JobState::Broken));
    let recipes = crate::flow::selected(&c.facts());
    preparing(&mut c, "prepare", recipes, at);
    let until = Some(at + c.settings.proof_timeout + 300);
    for later in [at + 10, at + 110] {
        let n = c.pass(later);
        assert_eq!(n.stage, Stage::Proof, "at {later}: {n:?}");
        assert_eq!(n.step, Step::Wait { until }, "at {later}: {n:?}");
        assert!(
            n.description.starts_with("Preparing the proof's inputs"),
            "at {later}: {n:?}"
        );
    }
}

#[test]
fn a_stopped_head_lets_no_finished_job_of_another_kind_clear_its_strikes() {
    // A fix that finished without its answer (unable, unchanged, or its
    // claim never pushed), or a judge that did, stays the job of its kind
    // on the revision. Three broken jobs of another kind stop the head; its
    // kind wanted again on the same revision, the finished job clears none
    // of their strikes, whether it was counted before the stop or is first
    // read after it, and nothing is started.
    for (stopper, other) in [
        (Kind::Judge, Kind::Red),
        (Kind::Judge, Kind::Findings),
        (Kind::Red, Kind::Judge),
    ] {
        for counted in [true, false] {
            let what = format!("{other:?} finished, counted: {counted}, {stopper:?} broke");
            let mut c = Case::new();
            // A judge, once wanted, stays wanted: red CI is decided first.
            if other == Kind::Judge {
                want(&mut c, other);
            }
            c.jobs.insert(other, job(&c, "finished", JobState::Done));
            if counted {
                want(&mut c, other);
                let n = looked(&mut c, 7000, &what);
                assert!(starts(other, &n.step), "{what}: {n:?}");
                match other {
                    Kind::Red => c.ci("success"),
                    Kind::Findings => c.threads(0),
                    _ => {}
                }
            }
            want(&mut c, stopper);
            let at = stopped(&mut c, stopper);
            match other {
                Kind::Judge => c.ci("success"),
                _ => want(&mut c, other),
            }
            if !counted {
                let n = looked(&mut c, at, &what);
                assert!(lost(&n), "{what}: {n:?}");
                assert_eq!(c.memory.strikes[&Failure::Lost], 3, "{what}");
            }
            let n = unstopped(&c, at + 3700);
            assert!(starts(other, &n.step), "{what}: {n:?}");
            let stage = if other == Kind::Judge {
                Stage::Review
            } else {
                Stage::Fix
            };
            holds(&mut c, stage, &[at + 3700, at + 86_500], &what);
        }
    }
}

#[test]
fn a_finished_job_counted_once_clears_no_strikes_earned_after_it() {
    // A turn that finished clears the broken jobs' strikes once, when it's
    // first counted. Read again, a fix counted before two judges broke
    // clears neither of their strikes; a judge's turn that finishes after
    // them still clears both.
    let mut c = Case::new();
    want(&mut c, Kind::Red);
    c.jobs.insert(Kind::Red, job(&c, "fix", JobState::Done));
    let n = looked(&mut c, 7000, "fix");
    assert!(starts(Kind::Red, &n.step), "{n:?}");
    c.ci("success");
    want(&mut c, Kind::Judge);
    let now = twice_broken(&mut c, Kind::Judge, 8000);
    c.ci("failure");
    let n = c.pass(now);
    assert!(starts(Kind::Red, &n.step), "{n:?}");
    assert_eq!(c.memory.strikes.get(&Failure::Lost), Some(&2));
    c.ci("success");
    let mut finished = job(&c, "finished-turn", JobState::Done);
    finished.started = now;
    c.jobs.insert(Kind::Judge, finished);
    let n = looked(&mut c, now + 100, "finished-turn");
    assert!(starts(Kind::Judge, &n.step), "{n:?}");
    assert!(!c.memory.strikes.contains_key(&Failure::Lost));
    assert_eq!(c.memory.lost_at, None);
}

#[test]
fn a_stale_finished_job_first_counted_after_broken_jobs_clears_no_strikes() {
    // A fix that ended before two judges broke, and was never counted while
    // CI was green, must not clear their strikes when CI goes red again and
    // counts it for the first time. A job started at the exact timestamp of
    // the last strike does not clear them either; a third broken job still
    // stops the head, and a push clears `lost_at` with the strikes.
    let mut c = Case::new();
    let mut old_fix = job(&c, "old-fix", JobState::Done);
    old_fix.started = 7000;
    c.jobs.insert(Kind::Red, old_fix);
    want(&mut c, Kind::Judge);
    let now = twice_broken(&mut c, Kind::Judge, 8000);
    let struck_at = c.memory.lost_at.expect("lost_at recorded on broken jobs");
    // Survives JSON round-trip.
    let round_trip: Memory =
        serde_json::from_str(&serde_json::to_string(&c.memory).unwrap()).unwrap();
    assert_eq!(round_trip.lost_at, Some(struck_at));
    c.ci("failure");
    let n = looked(&mut c, now, "old-fix");
    assert!(starts(Kind::Red, &n.step), "{n:?}");
    assert_eq!(c.memory.strikes.get(&Failure::Lost), Some(&2));
    assert_eq!(c.memory.lost_at, Some(struck_at));
    // Boundary: started == lost_at still does not clear strikes.
    let mut same_second = job(&c, "same-second", JobState::Done);
    same_second.started = struck_at;
    c.jobs.insert(Kind::Findings, same_second);
    c.ci("success");
    c.threads(1);
    let n = looked(&mut c, now + 200, "same-second");
    assert!(starts(Kind::Findings, &n.step), "{n:?}");
    assert_eq!(c.memory.strikes.get(&Failure::Lost), Some(&2));
    assert_eq!(c.memory.lost_at, Some(struck_at));
    // A third broken job still stops the head.
    let n = broke(&mut c, Kind::Findings, "broken-3", now + 400);
    assert!(lost(&n), "{n:?}");
    assert_eq!(c.memory.strikes.get(&Failure::Lost), Some(&3));
    // A push clears both strikes and lost_at.
    c.push("fresh-head");
    c.pass(now + 600);
    assert!(!c.memory.strikes.contains_key(&Failure::Lost));
    assert_eq!(c.memory.lost_at, None);
}

#[test]
fn a_stopped_head_proves_no_remapped_recipe() {
    // Three broken proofs of one recipe stop the head. A remapped recipe,
    // which none of their records match, proves nothing either.
    let mut c = Case::new();
    want(&mut c, Kind::Proof);
    let now = struck_twice(&mut c, Kind::Proof, 8000, proof_broke);
    let n = proof_broke(&mut c, "broken-3", now);
    assert!(lost(&n), "{n:?}");
    c.settings
        .proofs
        .insert("proof".into(), Recipe::Run(vec!["run proof v2".into()]));
    assert_eq!(unstopped(&c, now + 200).step, Step::Prove);
    holds(&mut c, Stage::Proof, &[now + 200, now + 3800], "remapped");
}

#[test]
fn unknown_mergeability_and_unreadable_merge_trees_back_off_and_escalate() {
    // strikes.py:38: mergeable and empty are decision read failures, not an endless uncounted wait.
    for kind in [Failure::Mergeable, Failure::Empty] {
        let mut c = Case::new();
        if kind == Failure::Mergeable {
            c.hub
                .edit_flow(crate::sim::REMI, 3, |s| s.merge_state = "UNKNOWN".into());
        } else {
            c.hub.edit_pull(crate::sim::REMI, 3, |p| {
                p["merge_commit_sha"] = serde_json::json!(super::TRUNK)
            });
        }
        assert_eq!(c.pass(700).step, Step::Retry { kind, at: 760 });
        assert_eq!(c.pass(730).step, Step::Retry { kind, at: 760 });
        assert_eq!(c.pass(760).step, Step::Retry { kind, at: 880 });
        let n = c.pass(880);
        assert_eq!(n.step, Step::Retry { kind, at: 1120 });
        assert_eq!(c.memory.strikes[&kind], 3);
        assert!(n.overdue_at.unwrap() <= 880);
        c.hub
            .edit_flow(crate::sim::REMI, 3, |s| s.merge_state = "CLEAN".into());
        c.hub.edit_pull(crate::sim::REMI, 3, |p| {
            p["merge_commit_sha"] = serde_json::Value::Null
        });
        assert_eq!(c.pass(900).step, Step::Merge);
        assert!(!c.memory.strikes.contains_key(&kind));
    }
}
#[test]
fn a_confirmed_update_request_waits_ten_minutes_for_github_to_push_it() {
    // passes.py / step.py:update_branch: a successful API request does not mean its push is visible yet.
    let mut c = Case::new();
    c.hub
        .edit_flow(crate::sim::REMI, 3, |s| s.merge_state = "BEHIND".into());
    assert_eq!(c.pass(700).step, Step::UpdateBranch);
    c.succeeded.insert(Failure::Update);
    assert_eq!(c.pass(701).step, Step::Wait { until: Some(1301) });
    c.succeeded.clear();
    assert_eq!(c.pass(800).step, Step::Wait { until: Some(1301) });
    assert_eq!(c.pass(1301).step, Step::UpdateBranch);
}

#[test]
fn queued_running_and_unknown_jobs_hold_each_kind_without_starting_another() {
    // handle.py:716 / 778; lost.py:94: queued, running and unknown are live work, not missing answers.
    for state in [JobState::Queued, JobState::Running, JobState::Unknown] {
        for kind in [Kind::Judge, Kind::Proof] {
            let mut c = Case::new();
            if kind == Kind::Judge {
                c.secret();
            } else {
                c.settings
                    .proofs
                    .insert("proof".into(), Recipe::Run(vec!["run proof".into()]));
                c.programs();
            }
            c.jobs.insert(kind, job(&c, "live", state));
            // A judge has the job timeout; a proof, a program, the proof timeout.
            let until = if kind == Kind::Judge { 4600 } else { 11800 };
            assert_eq!(c.view(800).step, Step::Wait { until: Some(until) });
        }
    }
}

#[test]
fn a_broken_proof_is_counted_while_its_replacement_waits_for_a_slot() {
    // lost.py:216: reserve the retry's time, but its replacement still waits behind another PR.
    let mut c = Case::new();
    c.settings
        .proofs
        .insert("proof".into(), Recipe::Run(vec!["run proof".into()]));
    c.programs();
    c.settings.proof_slots = Some(1);
    c.jobs
        .insert(Kind::Proof, job(&c, "broken-proof", JobState::Broken));
    assert_eq!(c.pass(1000).step, Step::Wait { until: Some(1060) });
    let other = job(&c, "other-pr-proof", JobState::Running);
    c.hub.pr(crate::sim::REMI, 4, &super::head(4));
    c.proof_data.live.push(ProofHolder {
        number: 4,
        job: other,
    });
    let n = c.pass(1100);
    assert_eq!(n.stage, Stage::ProofSlot);
    assert_eq!(n.step, Step::Wait { until: Some(1160) });
    assert_eq!(c.memory.strikes[&Failure::Lost], 1);
    assert_eq!(c.pass(1160).stage, Stage::ProofSlot);
    assert_eq!(c.memory.strikes[&Failure::Lost], 1);
    c.proof_data.live.clear();
    assert_eq!(c.pass(1200).step, Step::Prove);
}
