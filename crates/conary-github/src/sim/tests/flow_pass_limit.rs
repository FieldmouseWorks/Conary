//! A pass that meets GitHub's rate limit stops at it: it asks GitHub nothing
//! after, decides nothing on what it didn't read, and nothing lands, joins
//! or is granted because it stopped. The next pass goes on as if the
//! stopped one hadn't run (FieldmouseWorks/Conary#681).
use super::flow_pass_case::REPO;
use super::flow_pass_train::{gate, joined, seated_and_gating, state, train_repo};
use crate::flow::*;
use crate::sim::{Call, Hub};
use conary_core::ledger::State;

/// The `n`th call of `call` from now meets a secondary limit, GitHub asking
/// for a minute. A race runs just before the call it's for, so the limit is
/// armed by the race on the call before it.
fn limit_nth(h: &Hub, call: Call, n: usize) {
    fn arm(h: &Hub, call: Call, races: usize) {
        if races == 0 {
            h.limit(call, Some(60));
        } else {
            h.race(call, move |h| arm(h, call, races - 1));
        }
    }
    assert!(n >= 1);
    arm(h, call, if n == 1 { 0 } else { n });
}

#[test]
fn a_pass_stops_at_the_first_rate_limit_and_nothing_moves_because_it_stopped() {
    // Where in the pass the limit is met, and the call that meets it. Call
    // counts per pass of a seated PR: FlowSnapshot #1 is occupancy's, #2 the
    // decision's `read`, #3 evidence's; the train steps after every PR.
    let scenarios: &[(&str, Call, usize)] = &[
        ("the open list", Call::Pulls, 1),
        ("occupancy's snapshot", Call::FlowSnapshot, 1),
        ("the decision's snapshot", Call::FlowSnapshot, 2),
        ("the decision's statuses", Call::Statuses, 1),
        ("the head's tree", Call::Tree, 1),
        ("evidence's snapshot", Call::FlowSnapshot, 3),
        ("the PR's settled status", Call::FlowStatus, 1),
        ("the train's landing mark", Call::Mark, 1),
        ("the train's landing", Call::Land, 1),
    ];
    let mut failed = Vec::new();
    for &(name, call, n) in scenarios {
        let outcome = std::panic::catch_unwind(|| {
            let c = train_repo();
            let (id, commit) = seated_and_gating(&c);
            gate(&c, &commit, "success");
            let now = jobs::now();
            limit_nth(&c.hub, call, n);
            let before = c.hub.calls().len();
            let stopped = c.try_pass(now + 1);
            let calls = c.hub.calls();
            assert_eq!(
                calls.last(),
                Some(&call),
                "{name}: the limit wasn't the last call asked: {:?}",
                &calls[before..]
            );
            assert_eq!(
                calls[before..].iter().filter(|c| **c == call).count(),
                n,
                "{name}: the limit wasn't met where armed: {:?}",
                &calls[before..]
            );
            let err = match stopped {
                Ok(reports) => panic!("{name}: the pass went on past the limit: {reports:?}"),
                Err(e) => e,
            };
            let limit = crate::api::limit(&*err)
                .unwrap_or_else(|| panic!("{name}: the pass failed with no limit: {err}"));
            assert_eq!(limit.retry_after(), Some(60), "{name}");
            assert!(c.hub.merged(REPO, 3).is_none(), "{name}: it landed");
            assert_eq!(joined(&c), 1, "{name}: it left the train");
            // Its candidate goes no further than what was read before the
            // limit says: green on a gate read in full, never broken.
            assert!(
                matches!(state(&c, id), State::Gating | State::Green),
                "{name}: its candidate moved: {:?}",
                state(&c, id)
            );

            // GitHub answers again: the next pass lands it, as it would
            // have without the limit.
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
