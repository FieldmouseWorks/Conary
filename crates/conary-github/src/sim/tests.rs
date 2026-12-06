//! The simulated GitHub does what GitHub does, as far as the code under
//! test can tell.

use serde_json::json;

use super::*;
use crate::api::{Pulls, Source};
use crate::branches::{Branches, Merged};
use crate::train::{Forge, Message, PrMerge};
use crate::undo::Reverts;

const TRUNK: &str = "1111111111111111111111111111111111111111";

fn head(n: u64) -> String {
    format!("{n:0>40}")
}

/// A judge's provenance, as its producer reports it.
fn judge_provenance() -> conary_core::plugin::Provenance {
    use conary_core::plugin::{Context, Executed, Identity, Provenance};
    Provenance {
        by: Identity {
            engine: "fixture-engine".into(),
            session: Some("judge-session".into()),
        },
        execution: Executed {
            model: Some("fixture-model".into()),
            effort: Some("deliberate".into()),
            context: Context::Fresh,
        },
    }
}

/// Every reason the flow can require a judgment for.
fn every_reason() -> Vec<conary_core::plugin::Trigger> {
    use conary_core::plugin::Trigger::*;
    vec![
        R2,
        AuthorEngine,
        NoCi,
        Asked,
        RoundLimit,
        MajorDependency,
        Changed,
    ]
}

/// A judgment judged for every reason the flow can require, on what PR 3 of
/// `repo` shows on `hub` now.
fn judged_for_everything(hub: &Hub, repo: &str) -> crate::flow::Basis {
    crate::flow::Basis {
        why: every_reason(),
        context: crate::flow::read_judging_context(hub, repo, 3).unwrap(),
    }
}

fn hub() -> Hub {
    Hub::new(REMI, TRUNK)
}

fn message() -> Message {
    Message::new(
        "remi: a change",
        3,
        ["remi: a change\n\nCo-authored-by: A <a@b>"],
    )
}

#[test]
fn heads_merged_in_any_order_make_one_tree() {
    let hub = hub();
    for n in [3, 4] {
        hub.pr(REMI, n, &head(n));
    }
    for (branch, order) in [("a", [3, 4]), ("b", [4, 3])] {
        hub.create_branch(REMI, branch, TRUNK).unwrap();
        for n in order {
            assert!(matches!(
                hub.merge(REMI, branch, &head(n), "m").unwrap(),
                Merged::Commit { .. }
            ));
        }
    }
    let tree = |b| hub.tree(REMI, &hub.branch_at(REMI, b).unwrap()).unwrap();
    assert_eq!(tree("a"), tree("b"));
    assert_eq!(tree("a"), tree_of(&[head(3), head(4)]));
    assert_eq!(hub.held(REMI, "a"), [head(3), head(4)]);
    // A head a branch holds already is merged already.
    assert_eq!(
        hub.merge(REMI, "a", &head(3), "m").unwrap(),
        Merged::Already
    );
}

#[test]
fn a_patch_that_clashes_conflicts_only_where_the_other_changed() {
    let hub = hub();
    for n in [3, 4, 5] {
        hub.pr(REMI, n, &head(n));
    }
    hub.clash(&head(4), &head(3));
    hub.create_branch(REMI, "b", TRUNK).unwrap();
    hub.merge(REMI, "b", &head(4), "m").unwrap();
    assert_eq!(
        hub.merge(REMI, "b", &head(3), "m").unwrap(),
        Merged::Conflict
    );
    assert!(matches!(
        hub.merge(REMI, "b", &head(5), "m").unwrap(),
        Merged::Commit { .. }
    ));
    // One that clashes with everything merges onto nothing new alone.
    hub.clash_with_all(&head(5));
    hub.create_branch(REMI, "c", TRUNK).unwrap();
    hub.merge(REMI, "c", &head(5), "m").unwrap();
    assert_eq!(
        hub.merge(REMI, "c", &head(4), "m").unwrap(),
        Merged::Conflict
    );
}

#[test]
fn a_revert_merged_with_trunk_leaves_out_only_what_it_reverts() {
    let hub = hub();
    let after = hub.add(TRUNK, "x");
    let trunk = hub.add(&after, "y");
    hub.set_branch(REMI, "main", &trunk);
    let before = hub.tree(REMI, TRUNK).unwrap();
    let revert = hub.make_commit(REMI, &before, &after, "undo x").unwrap();
    hub.create_branch(REMI, "undo", &revert).unwrap();
    let Merged::Commit { tree, .. } = hub.merge(REMI, "undo", &trunk, "m").unwrap() else {
        panic!("didn't merge");
    };
    assert_eq!(tree, tree_of(&["y"]));
    // Trunk took x out some other way: the revert changes nothing.
    let out = hub.take_out(&trunk, "x");
    hub.set_branch(REMI, "main", &out);
    hub.set_branch(REMI, "undo", &revert);
    let Merged::Commit { tree, .. } = hub.merge(REMI, "undo", &out, "m").unwrap() else {
        panic!("didn't merge");
    };
    assert_eq!(tree, hub.tree(REMI, &out).unwrap());
    // And one that clashes with what came after it conflicts.
    hub.clash("x", "y");
    hub.set_branch(REMI, "undo", &revert);
    assert_eq!(
        hub.merge(REMI, "undo", &trunk, "m").unwrap(),
        Merged::Conflict
    );
}

#[test]
fn a_landing_squashes_links_and_closes_and_refuses_a_moved_head() {
    let hub = hub();
    hub.pr(REMI, 3, &head(3));
    assert_eq!(
        hub.land(REMI, 3, &head(4), &message()).unwrap(),
        PrMerge::Refused("Head branch was modified".into())
    );
    assert_eq!(
        hub.land(REMI, 3, &head(3), &message()).unwrap(),
        PrMerge::Merged
    );
    let trunk = hub.branch_at(REMI, "main").unwrap();
    assert_eq!(hub.parents(&trunk), [TRUNK]);
    // Its squash says the message it was given.
    assert_eq!(
        hub.commit(REMI, &trunk).unwrap().commit.unwrap().message,
        Some(message().whole())
    );
    assert_eq!(hub.holding(&trunk), [head(3)]);
    assert_eq!(hub.commit_pulls(REMI, &trunk).unwrap(), [3]);
    let pr = hub.pull(REMI, 3).unwrap();
    assert!(pr.is_merged() && pr.state == "closed");
    assert_eq!(pr.merge_commit_sha.as_deref(), Some(trunk.as_str()));
    let events: Vec<_> = hub
        .timeline(REMI, 3)
        .unwrap()
        .into_iter()
        .filter_map(|e| e.event)
        .collect();
    assert_eq!(events, ["merged", "closed"]);
    assert_eq!(
        hub.land(REMI, 3, &head(3), &message()).unwrap(),
        PrMerge::Refused("Pull Request is not mergeable".into())
    );
    // GitHub's own merges are its own, a person's commits aren't.
    assert!(!hub.commit(REMI, &head(3)).unwrap().made_by_github());
    hub.create_branch(REMI, "b", TRUNK).unwrap();
    hub.pr(REMI, 4, &head(4));
    let Merged::Commit { sha, .. } = hub.merge(REMI, "b", &head(4), "m").unwrap() else {
        panic!("didn't merge");
    };
    assert!(hub.commit(REMI, &sha).unwrap().made_by_github());
}

#[test]
fn a_failing_call_does_nothing_and_a_lost_answer_hides_what_was_done() {
    let hub = hub();
    hub.pr(REMI, 3, &head(3));
    hub.fail(Call::Land.pr(3));
    assert!(
        hub.land(REMI, 3, &head(3), &message())
            .unwrap_err()
            .unavailable
    );
    assert_eq!(hub.pull(REMI, 3).unwrap().state, "open");
    hub.heal(Call::Land);
    hub.lose(Call::Land);
    assert!(hub.land(REMI, 3, &head(3), &message()).is_err());
    assert!(hub.pull(REMI, 3).unwrap().is_merged());
    // Narrowed to a repo, a status, or a PR, it's only those.
    hub.fail(Call::Mark.repo(REMI).mark(Mark::Red));
    assert!(hub.mark(REMI, &head(3), Mark::Red, "red", None).is_err());
    hub.mark(REMI, &head(3), Mark::Waiting, "waiting", None)
        .unwrap();
    assert_eq!(hub.latest(&head(3)), Some(Mark::Waiting));
    hub.fail(Call::Pull.pr(4));
    assert!(hub.pull(REMI, 3).is_ok());
    assert_eq!(hub.count(Call::Land), 2);
}

#[test]
fn a_stale_read_answers_from_before_and_catches_up() {
    let hub = hub();
    hub.pr(REMI, 3, &head(3));
    hub.stale(Call::Pull);
    hub.land(REMI, 3, &head(3), &message()).unwrap();
    assert!(!hub.pull(REMI, 3).unwrap().is_merged());
    // Another endpoint shows it already.
    assert_eq!(hub.pulls(REMI, Pulls::Open).unwrap().len(), 0);
    hub.fresh(Call::Pull);
    assert!(hub.pull(REMI, 3).unwrap().is_merged());
}

#[test]
fn a_race_changes_github_just_before_its_call_once() {
    let hub = hub();
    hub.pr(REMI, 3, &head(3));
    hub.race(Call::Land.pr(3), |hub| hub.push(REMI, 3, &head(33)));
    assert_eq!(
        hub.land(REMI, 3, &head(3), &message()).unwrap(),
        PrMerge::Refused("Head branch was modified".into())
    );
    assert_eq!(
        hub.land(REMI, 3, &head(33), &message()).unwrap(),
        PrMerge::Merged
    );
}

#[test]
fn answers_come_in_githubs_own_shapes() {
    let hub = hub();
    hub.pr(REMI, 3, &head(3));
    hub.touch(&head(3), &["docs/a.md", "src/b.rs"]);
    let pr = hub.pull(REMI, 3).unwrap();
    assert_eq!((pr.number, pr.head.sha.as_str()), (3, head(3).as_str()));
    assert!(pr.targets_trunk());
    // Statuses newest first, the steward's settling the oldest.
    hub.post_status(&head(3), json!({"context": "gate", "state": "pending"}));
    let statuses = hub.statuses(REMI, &head(3)).unwrap();
    assert_eq!(statuses[0].context, "gate");
    assert_eq!(statuses[1].creator.as_ref().unwrap().login, STEWARD);
    // What a comparison lists, against the merge base.
    let paths = hub.files(REMI, TRUNK, &head(3)).unwrap();
    let listed: Vec<_> = paths.files.iter().map(|t| t.path.as_str()).collect();
    assert_eq!(listed, ["docs/a.md", "src/b.rs"]);
    assert_eq!(
        hub.asked(Call::Files),
        [vec![REMI.to_owned(), TRUNK.into(), head(3)]]
    );
    hub.ci(&head(3), &[("check / check", "success")]);
    let runs = hub.check_runs(REMI, &head(3)).unwrap();
    assert_eq!(runs[0].conclusion.as_deref(), Some("success"));
    assert!(runs[0].check_suite.is_some());
    hub.put_reviews(
        REMI,
        3,
        json!([{"body": "looks fine", "commit_id": head(3)}]),
    );
    assert_eq!(
        hub.reviews(REMI, 3).unwrap()[0].body.as_deref(),
        Some("looks fine")
    );
}

#[test]
fn the_merge_base_is_the_newest_common_ancestor_whichever_way_round() {
    let hub = hub();
    let b = hub.add(TRUNK, "x");
    // A merge whose first parent is the older commit, and a revert of x
    // on b: b is their merge base, however far trunk is from either.
    let m = "a".repeat(40);
    hub.commit_as(&m, &[TRUNK.into(), b.clone()], hub.patches(&b));
    let u = hub.take_out(&b, "x");
    let before = hub.patches(TRUNK);
    let w = hub.world.borrow();
    assert_eq!(w.merge_base(&u, &m), Some(b.clone()));
    assert_eq!(w.merge_base(&m, &u), Some(b));
    // So merging the merge into the revert keeps x out.
    assert_eq!(w.three_way(&u, &m), Some(before));
}

#[test]
fn a_comparison_lists_what_head_took_out_as_well_as_what_it_added() {
    let hub = hub();
    let kept = hub.add(TRUNK, "y");
    let after = hub.add(&kept, "x");
    hub.touch("x", &["CODEOWNERS"]);
    hub.touch("y", &["src/y.rs"]);
    let undo = hub.take_out(&after, "x");
    let paths = hub.files(REMI, &after, &undo).unwrap();
    let listed: Vec<_> = paths.files.iter().map(|t| t.path.as_str()).collect();
    assert_eq!(listed, ["CODEOWNERS"]);
}

#[test]
fn per_repository_state_and_faults_ignore_repository_case() {
    use crate::anchor::Anchors;
    use crate::flow::{Read, Write};
    use crate::notes::Notes;

    let hub = hub();
    let lower = REMI.to_ascii_lowercase();
    let upper = REMI.to_ascii_uppercase();
    hub.pr(REMI, 3, &head(3));
    hub.pr(REMI, 4, &head(4));

    // Refused merges match regardless of repository case.
    hub.refuse(REMI, 3, "blocked");
    assert_eq!(
        hub.land(&lower, 3, &head(3), &message()).unwrap(),
        PrMerge::Refused("blocked".into())
    );
    assert!(!hub.pull(REMI, 3).unwrap().is_merged());
    hub.refuse(&lower, 4, "also blocked");
    assert_eq!(
        hub.land(&upper, 4, &head(4), &message()).unwrap(),
        PrMerge::Refused("also blocked".into())
    );
    assert!(!hub.pull(REMI, 4).unwrap().is_merged());

    // Recorded merges match regardless of repository case.
    hub.create_branch(REMI, "b", TRUNK).unwrap();
    assert!(matches!(
        hub.merge(&lower, "b", &head(3), "m").unwrap(),
        Merged::Commit { .. }
    ));
    assert_eq!(hub.merges(REMI), vec![("b".into(), head(3))]);
    assert_eq!(hub.merges(&upper), vec![("b".into(), head(3))]);

    // Dispatched workflow runs match regardless of repository case.
    let inputs = BTreeMap::from([("dispatch_id".into(), "d1".into())]);
    Write::dispatch(&hub, &lower, "ci.yml", "main", &inputs).unwrap();
    let runs = Read::workflow_runs(&hub, REMI, "ci.yml", 0).unwrap();
    assert_eq!(runs.len(), 1);
    let run_id = runs[0].id;
    assert!(
        Read::dispatched_run(&hub, &upper, run_id)
            .unwrap()
            .is_some()
    );
    assert_eq!(hub.dispatched(REMI).len(), 1);
    hub.finish_workflow(&upper, run_id, "success");
    assert_eq!(
        Read::dispatched_run(&hub, &lower, run_id)
            .unwrap()
            .unwrap()
            .conclusion
            .as_deref(),
        Some("success")
    );

    // Push attribution matches regardless of repository case.
    hub.pushed_by(REMI, HEAD_REF, &head(3), "bot", "Bot");
    let pushes = Read::pushes(&hub, &lower, HEAD_REF).unwrap();
    assert_eq!(pushes.get(&head(3)).map(|u| u.login.as_str()), Some("bot"));

    // Anchor refs match regardless of repository case.
    let first = Anchors::set(&hub, REMI, "refs/conary/ledger", None, "op 1").unwrap();
    assert_eq!(
        Anchors::get(&hub, &lower, "refs/conary/ledger")
            .unwrap()
            .unwrap()
            .commit,
        first
    );
    assert_eq!(
        hub.ref_at(&upper, "refs/conary/ledger").as_deref(),
        Some(first.as_str())
    );
    assert!(Anchors::set(&hub, &lower, "refs/conary/ledger", None, "clash").is_err());
    let second = Anchors::set(&hub, &lower, "refs/conary/ledger", Some(&first), "op 2").unwrap();
    assert_ne!(second, first);
    hub.put_back_ref(&upper, "refs/conary/ledger", &first);
    assert_eq!(
        hub.ref_at(REMI, "refs/conary/ledger").as_deref(),
        Some(first.as_str())
    );

    // Notes refs match regardless of repository case.
    let files = vec![("aa/bb".into(), "note".into())];
    Notes::set(&hub, REMI, "refs/notes/conary", None, &files).unwrap();
    assert!(
        Notes::get(&hub, &lower, "refs/notes/conary")
            .unwrap()
            .is_some()
    );
    assert!(Notes::set(&hub, &upper, "refs/notes/conary", None, &files).is_err());

    // Repo-scoped faults match regardless of repository case.
    hub.fail(Call::Pull.repo(REMI));
    assert!(hub.pull(&lower, 3).is_err());
    hub.heal(Call::Pull);
}

mod flow;

mod flow_ci;

mod flow_queue;
mod flow_recover;
mod flow_required;

mod flow_reader;

mod flow_markers;

mod flow_judged;
// A judgment's discussion digest across account renames and its versions.
mod flow_judged_renamed;
// A judge's verdict carried to a head whose own change didn't move.
mod flow_carry;
// A clean review carried to a head whose own change didn't move.
mod flow_carry_review;

mod flow_gates;

mod flow_case;

mod flow_connector;
mod flow_pushed;
mod flow_rounds;
mod flow_stuck;
mod flow_two_pass;

mod flow_jobs;

mod flow_renovate;

mod flow_proofs;

mod flow_answers;

mod flow_waits;

mod flow_claims;

mod flow_lost;

mod flow_trains;

mod flow_scope;

mod flow_conflicts;

mod flow_deps;

mod flow_slots;

mod flow_ci_case;
mod flow_legs;

mod flow_docs;

mod flow_findings;

mod flow_defaults;

mod flow_obligations;

mod flow_pass;

mod flow_pass_case;

mod flow_pass_ask;

mod flow_pass_review;
// A carried judgment's evidence: its receipt on the head it judged.
mod flow_pass_carry;

mod flow_pass_service;

mod flow_pass_slots;

mod flow_deadlines;
mod flow_degraded;
mod flow_degraded_marks;
mod flow_degraded_reads;
mod flow_priority;
mod flow_proof_history;
mod flow_reads_sized;

mod flow_pause;
mod flow_switches;

mod flow_pass_landing;

mod flow_deferred;
mod flow_pass_lock;

mod flow_pass_settled;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod flow_pass_wait;

mod flow_pass_limit;
mod flow_pass_train;

mod flow_train_leaving;
mod flow_train_leaving_sweep;
mod flow_train_seats;

mod flow_seat_reads;
mod flow_status_cap;

mod flow_pass_r3;

mod flow_pass_r4;

mod flow_pass_r5;
// The machine's own accounts, matched by id across a rename (Conary#656).
mod flow_accounts;

mod flow_pass_v4;

mod flow_pass_author;

mod flow_pass_threads;

mod flow_adapters;
mod flow_doors;
mod flow_pass_context;
mod flow_runner_lost;
mod flow_stage_labels;
mod flow_uncertain;

mod events;
mod events_concurrent;
mod events_etags;
mod events_kept;
mod events_leftovers;
mod events_limit;
mod events_pause;
mod events_recovery;
mod events_retire;
mod events_stop;
mod events_store;
mod events_store_admin;
mod events_store_v2;
mod events_store_v2_reap_export;
mod events_store_v2_runtime;
mod github_http;

mod events_revision;
