//! A pass that meets GitHub's rate limit stops at it: it asks GitHub nothing
//! after, decides nothing on what it didn't read, and nothing lands, joins
//! or is granted because it stopped. The next pass goes on as if the
//! stopped one hadn't run (FieldmouseWorks/Conary#681).
use super::flow_pass_case::{Case, REPO};
use super::flow_pass_train::{gate, in_flight, joined, seated_and_gating, state, train_repo};
use crate::flow::*;
use crate::sim::{Call, Hub, On};
use conary_core::ledger::State;

/// The `n`th call `on` covers from now meets a secondary limit, GitHub
/// asking for a minute. A race runs just before the call it's for, so the
/// limit is armed by the race on the call before it.
fn limit_nth(h: &Hub, on: On, n: usize) {
    fn arm(h: &Hub, on: On, races: usize) {
        if races == 0 {
            h.limit(on, Some(60));
        } else {
            h.race(on.clone(), move |h| arm(h, on, races - 1));
        }
    }
    assert!(n >= 1);
    arm(h, on, if n == 1 { 0 } else { n });
}

/// Runs a pass whose `n`th call `on` covers meets the limit, and checks it
/// stopped there: that call the last one asked, and the pass failed with
/// the limit and its wait.
fn stopped_at(c: &Case, name: &str, call: Call, on: On, n: usize, now: u64) {
    limit_nth(&c.hub, on, n);
    let before = c.hub.calls().len();
    let stopped = c.try_pass(now);
    let calls = c.hub.calls();
    assert_eq!(
        calls.last(),
        Some(&call),
        "{name}: the limit wasn't the last call asked: {:?}",
        &calls[before..]
    );
    let err = match stopped {
        Ok(reports) => panic!("{name}: the pass went on past the limit: {reports:?}"),
        Err(e) => e,
    };
    let limit = crate::api::limit(&*err)
        .unwrap_or_else(|| panic!("{name}: the pass failed with no limit: {err}"));
    assert_eq!(limit.retry_after(), Some(60), "{name}");
}

/// Each scenario run on its own, every failure reported together.
fn each<T: Copy + std::panic::RefUnwindSafe>(
    scenarios: &[(&str, T)],
    run: impl Fn(&str, T) + std::panic::RefUnwindSafe,
) {
    let mut failed = Vec::new();
    for &(name, scenario) in scenarios {
        if let Err(err) = std::panic::catch_unwind(|| run(name, scenario)) {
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

/// Where in a pass the limit is met: the call that meets it, whether only
/// calls about the train's candidate commit count, and which of them.
type Where = (Call, bool, usize);

fn on(call: Call, candidate: bool, commit: &str) -> On {
    if candidate {
        On::from(call).with(commit)
    } else {
        On::from(call)
    }
}

#[test]
fn a_seated_pr_stays_seated_and_lands_after_a_pass_stopped_at_a_limit() {
    // Call counts per pass of a seated PR: FlowSnapshot #1 is occupancy's,
    // #2 the decision's `read`, #3 evidence's; the train steps after every
    // PR, reading its candidate's checks before it marks and lands.
    let scenarios: &[(&str, Where)] = &[
        ("the open list", (Call::Pulls, false, 1)),
        ("occupancy's snapshot", (Call::FlowSnapshot, false, 1)),
        ("the decision's snapshot", (Call::FlowSnapshot, false, 2)),
        ("the decision's statuses", (Call::Statuses, false, 1)),
        ("the head's tree", (Call::Tree, false, 1)),
        ("evidence's snapshot", (Call::FlowSnapshot, false, 3)),
        ("the PR's settled status", (Call::FlowStatus, false, 1)),
        ("the candidate's check runs", (Call::CheckRuns, true, 1)),
        ("the candidate's statuses", (Call::Statuses, true, 1)),
        ("the train's landing mark", (Call::Mark, false, 1)),
        ("the train's landing", (Call::Land, false, 1)),
    ];
    each(scenarios, |name, (call, candidate, n)| {
        let c = train_repo();
        let (id, commit) = seated_and_gating(&c);
        gate(&c, &commit, "success");
        let now = jobs::now();
        stopped_at(&c, name, call, on(call, candidate, &commit), n, now + 1);
        assert!(c.hub.merged(REPO, 3).is_none(), "{name}: it landed");
        assert_eq!(joined(&c), 1, "{name}: it left the train");
        // Its candidate goes no further than what was read before the
        // limit says: green on a gate read in full, never red or broken.
        assert!(
            matches!(state(&c, id), State::Gating | State::Green),
            "{name}: its candidate moved: {:?}",
            state(&c, id)
        );

        // GitHub answers again: the next pass lands it, as it would have
        // without the limit.
        c.hub.heal(call);
        let reports = c.pass(now + 2, false);
        assert_eq!(reports[0].error, None, "{name}: {reports:?}");
        assert!(
            c.hub.merged(REPO, 3).is_some(),
            "{name}: it didn't land after"
        );
        assert!(
            matches!(state(&c, id), State::Finished { .. }),
            "{name}: {:?}",
            state(&c, id)
        );
    });
}

#[test]
fn a_pr_ready_to_join_joins_nothing_on_a_pass_stopped_at_a_limit_and_joins_after() {
    // Call counts on the pass that would seat it: FlowSnapshot #1 is
    // occupancy's, #2 the decision's `read`, #3 evidence's, and the rest
    // its effect's re-reads before the permission is used. Whether the
    // limit met a write of its effect: a write GitHub refused fails as any
    // refused write does, and is tried again.
    let scenarios: &[(&str, (Where, bool))] = &[
        (
            "occupancy's snapshot",
            ((Call::FlowSnapshot, false, 1), false),
        ),
        (
            "the decision's snapshot",
            ((Call::FlowSnapshot, false, 2), false),
        ),
        (
            "evidence's snapshot",
            ((Call::FlowSnapshot, false, 3), false),
        ),
        (
            "the effect's first re-read",
            ((Call::FlowSnapshot, false, 4), false),
        ),
        (
            "the effect's second re-read",
            ((Call::FlowSnapshot, false, 5), false),
        ),
        ("the stage label", ((Call::FlowStage, false, 1), true)),
        (
            "the PR's settled status",
            ((Call::FlowStatus, false, 1), true),
        ),
    ];
    each(scenarios, |name, ((call, candidate, n), wrote)| {
        let c = train_repo();
        let now = jobs::now();
        stopped_at(&c, name, call, on(call, candidate, ""), n, now);
        assert_eq!(joined(&c), 0, "{name}: it joined");
        assert!(in_flight(&c).is_none(), "{name}: a candidate was built");
        assert!(c.hub.merged(REPO, 3).is_none(), "{name}: it landed");

        // GitHub answers again: the next pass seats it. A refused write's
        // retry comes first, as for any write GitHub refused.
        c.hub.heal(call);
        let mut reports = c.pass(now + 1, false);
        let step = &reports[0].next.as_ref().unwrap().step;
        if let (true, Step::Retry { at, .. }) = (wrote, step) {
            let at = (*at).max(now + 2);
            reports = c.pass(at, false);
        }
        assert_eq!(reports[0].error, None, "{name}: {reports:?}");
        assert_eq!(
            reports[0].next.as_ref().unwrap().step,
            Step::JoinTrain,
            "{name}: {reports:?}"
        );
        assert_eq!(joined(&c), 1, "{name}");
        assert!(in_flight(&c).is_some(), "{name}: no candidate after");
    });
}
