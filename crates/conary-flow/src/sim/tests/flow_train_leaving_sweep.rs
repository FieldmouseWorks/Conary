//! The single-call sweep over a PR decided out of an open landing, its
//! revoke refused for good (FieldmouseWorks/Conary#684): each call of the
//! pass that takes it out fails in turn, once, as GitHub's own error. None
//! merges it, none keeps it in, none breaks or reddens a candidate for the
//! PR behind it, and that PR lands.
//!
//! The leaving pass makes some 270 calls, each case a train built from
//! scratch, so the whole sweep takes minutes. Its first shard, every eighth
//! call from the first, runs with every test run; the other seven run by
//! name. Whoever changes `train/land.rs`, the step in `train.rs` or
//! `flow/train.rs` runs the whole sweep before opening their PR:
//!
//! `cargo test -p conary-github --lib -- --include-ignored flow_train_leaving_sweep`
use super::flow_pass_case::REPO;
use super::flow_pass_train::{state, train_repo};
use super::flow_train_leaving::{
    candidates, failed_merge, hold_5, merges_asked, op_of, open_landing, refuse_revoke, seven_lands,
};
use crate::flow::*;
use conary_core::ledger::State;

/// Fails the `i`th call of the leaving pass: `Ok(false)` when that pass
/// makes no `i`th call, the sweep's end.
fn fails_call(i: usize) -> Result<bool, String> {
    let c = train_repo();
    let (id, _) = open_landing(&c, failed_merge);
    hold_5(&c.hub);
    refuse_revoke(&c.hub);
    let now = jobs::now() + 6;
    let before = c.hub.calls().len();
    c.hub.fail_call(i);
    // A pass whose open list fails fails whole, and is booked again.
    let reports = c.try_pass(now);
    if c.hub.calls().len() - before <= i {
        return Ok(false);
    }
    let mut said = format!("{reports:?}");
    // Its retry, and the step's, come due.
    for t in [1, 200, 400, 1000] {
        if c.hub.merged(REPO, 5).is_some() {
            return Err(format!("5 merged: {said}"));
        }
        said = format!("{:?}", c.pass(now + t, false));
    }
    if c.hub.merged(REPO, 5).is_some() || merges_asked(&c, 5) != 1 {
        return Err(format!("5 merged: {said}"));
    }
    if op_of(&c, "leave", 5).len() != 1 {
        return Err(format!("5 didn't leave: {said}"));
    }
    if matches!(state(&c, id), State::Green | State::Gating | State::Red) {
        return Err(format!("its candidate is {:?}", state(&c, id)));
    }
    seven_lands(&c, id, now + 1001)?;
    if candidates(&c)
        .iter()
        .any(|prs| prs.contains(&5) && prs.len() > 2)
    {
        return Err(format!("5 built again: {:?}", candidates(&c)));
    }
    Ok(true)
}

/// Sweeps one `k`th of the leaving pass's calls, every `SHARDS`th from `k`,
/// so the shards run side by side.
fn sweep(k: usize) {
    let mut failed = Vec::new();
    let mut i = k;
    loop {
        match std::panic::catch_unwind(|| fails_call(i)) {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => break,
            Ok(Err(why)) => failed.push(format!("call {i}: {why}")),
            Err(panic) => failed.push(format!(
                "call {i}: panicked: {}",
                panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                    .unwrap_or_default()
            )),
        }
        i += SHARDS;
    }
    assert!(
        i > SHARDS || k == 0,
        "the leaving pass made fewer than {k} calls"
    );
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

const SHARDS: usize = 8;

#[test]
fn single_call_sweep_0() {
    sweep(0);
}
#[test]
#[ignore = "the whole single-call sweep takes minutes: run it by name (module doc)"]
fn single_call_sweep_1() {
    sweep(1);
}
#[test]
#[ignore = "the whole single-call sweep takes minutes: run it by name (module doc)"]
fn single_call_sweep_2() {
    sweep(2);
}
#[test]
#[ignore = "the whole single-call sweep takes minutes: run it by name (module doc)"]
fn single_call_sweep_3() {
    sweep(3);
}
#[test]
#[ignore = "the whole single-call sweep takes minutes: run it by name (module doc)"]
fn single_call_sweep_4() {
    sweep(4);
}
#[test]
#[ignore = "the whole single-call sweep takes minutes: run it by name (module doc)"]
fn single_call_sweep_5() {
    sweep(5);
}
#[test]
#[ignore = "the whole single-call sweep takes minutes: run it by name (module doc)"]
fn single_call_sweep_6() {
    sweep(6);
}
#[test]
#[ignore = "the whole single-call sweep takes minutes: run it by name (module doc)"]
fn single_call_sweep_7() {
    sweep(7);
}
