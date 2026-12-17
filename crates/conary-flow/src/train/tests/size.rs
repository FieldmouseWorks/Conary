//! What `train_size`'s published description says about it: its default's
//! one home, and what a red candidate costs as the train incurs it.

use std::collections::BTreeSet;

use super::*;

const GATE: &str = "check / check";

/// `train_size`'s description in the published schema.
fn described() -> String {
    let flow = crate::flow::schema::flow().unwrap();
    flow["$defs"]["Settings"]["properties"]["train_size"]["description"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn train_sizes_default_is_published_only_from_its_constant() {
    let flow = crate::flow::schema::flow().unwrap();
    let option = &flow["$defs"]["Settings"]["properties"]["train_size"];
    assert_eq!(option["default"], json!(DEFAULT_SIZE.get()));
    let described = described();
    let default = DEFAULT_SIZE.to_string();
    assert!(
        !described
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == default),
        "the description copies the default: {described}"
    );
}

/// Gate runs a train of `n` changes, PR `culprit` among them failing every
/// gate it's in, makes until the culprit is red alone: every candidate's
/// first run, and every second try the train asks GitHub for.
fn gate_runs(n: u64, culprit: u64) -> usize {
    let dir = tempfile::tempdir().unwrap();
    let mut store = store(&dir);
    let prs: Vec<u64> = (3..3 + n).collect();
    let hub = github(&prs);
    join_all(&mut store, &hub, &prs);
    let mut gated = BTreeSet::new();
    let mut stepped = step_once(&mut store, &hub);
    for _ in 0..100 {
        match &stepped.now {
            Now::Idle => {
                assert!(joined(&store).is_empty());
                return gated.len() + hub.count(Call::FlowRerun);
            }
            Now::Gating { candidate, prs, .. } if gated.insert(*candidate) => {
                let commit = commit_of(&store, *candidate);
                let first = if prs.contains(&culprit) {
                    "failure"
                } else {
                    "success"
                };
                hub.ci(&commit, &[(GATE, first)]);
            }
            // A failure's second try, which the train asked for, fails too.
            Now::Gating { candidate, .. } => {
                hub.finish_again(&commit_of(&store, *candidate), "failure");
            }
            _ => {}
        }
        stepped = step_once(&mut store, &hub);
    }
    panic!("the train never settled: {:?}", stepped.now);
}

#[test]
fn a_red_candidate_costs_the_gate_runs_train_sizes_description_states() {
    assert!(
        described().contains("about 3·log2(N)+1 more runs after the first failure"),
        "{}",
        described()
    );
    for n in [2, 4, DEFAULT_SIZE.get() as u64] {
        for culprit in [3, 2 + n] {
            let after_first = gate_runs(n, culprit) - 1;
            assert_eq!(
                after_first,
                3 * n.ilog2() as usize + 1,
                "{n} changes, PR {culprit} red"
            );
        }
    }
}
