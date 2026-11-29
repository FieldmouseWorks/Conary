//! Gate reuse asked locally ([`covers`]): whether one attested pass on a
//! tree covers named checks, under the lookup's rules but the requester's
//! and "the same gate" (FieldmouseWorks/Conary#707).

use std::collections::BTreeSet;

use super::*;

/// The checks the machine's deploy step asks about.
const ASKED: [&str; 2] = ["crates", "vm-tests"];

/// What a gate evaluated: every check the flake has, built, cached or
/// skipped.
fn evaluated() -> Value {
    json!(["agents", "crates", "docs", "vm-tests"])
}

fn names(checks: &[&str]) -> BTreeSet<String> {
    checks.iter().map(|c| (*c).to_owned()).collect()
}

/// What `covers` says of `commit` and `tree`, for `checks`.
fn covered_at(
    hub: &Hub,
    ledger: Result<&Ledger, String>,
    commit: &str,
    tree: &str,
    checks: &[&str],
) -> Answer {
    let asked = Asked {
        repo: repo(),
        commit: commit.into(),
        tree: tree.into(),
        checks: names(checks),
    };
    covers(hub, hub, ledger, &config(), &asked)
}

/// What `covers` says of [`PUSH`] and its tree, for `checks`.
fn covered(hub: &Hub, checks: &[&str]) -> Answer {
    covered_at(
        hub,
        Ok(&Ledger::default()),
        PUSH,
        &hub.tree_at(PUSH),
        checks,
    )
}

/// PR #7's gate passed on its merge with trunk, attested, skipping
/// `skipped` and saying it evaluated `checks`.
fn pr_passes_checking(hub: &Hub, gate: &Value, skipped: &[&str], checks: Option<&Value>) -> u64 {
    let tree = hub.tree_at(HEAD);
    passes_checking(
        hub,
        Ran {
            base: Some(TRUNK),
            commit: HEAD,
            tree: &tree,
        },
        gate,
        skipped,
        checks,
        |_| {},
        |s| s,
    )
}

#[test]
fn a_landed_candidates_attested_pass_covering_the_checks_is_a_hit_and_the_ledger_only_says_where() {
    use crate::train;

    let hub = Hub::new(REPO, TRUNK);
    let head = "0000000000000000000000000000000000000008";
    let dir = tempfile::tempdir().unwrap();
    let (mut store, candidate) = gating(&hub, dir.path(), head);
    let c = store.ledger().candidate(candidate).unwrap();
    let (commit, tree) = (c.commit.to_string(), c.tree.to_string());
    let g = gate(&hub, SIGNER_SHA);
    let run = passes_checking(
        &hub,
        Ran {
            base: None,
            commit: &commit,
            tree: &tree,
        },
        &g,
        // The train counts no pass that skipped a check unless a machine
        // proof of the candidate covers it, and none does here.
        &[],
        Some(&evaluated()),
        |_| {},
        |s| s,
    );
    // The train lands it on that pass, as the machine's does, and then the
    // deploy step asks about the commit trunk is at.
    let stepped = train::step(
        &mut store,
        &hub,
        &hub,
        &steward(),
        &repo(),
        &train_settings(),
    )
    .unwrap();
    assert_eq!(stepped.landed, [8], "{:?}", stepped.now);
    let landed = hub.merged(REPO, 8).unwrap();
    assert_ne!(landed, commit);
    assert_eq!(hub.tree_at(&landed), tree);
    let ledger = store.ledger();
    assert!(
        ledger
            .train(&repo())
            .unwrap()
            .candidates()
            .contains(&candidate)
    );

    let a = covered_at(&hub, Ok(ledger), &landed, &tree, &ASKED);
    assert_eq!(a, hit(run));
    assert_eq!(
        Value::Object(a.json()),
        json!({"evidence": "hit", "run": hit(run).run()})
    );
    // A ledger that doesn't name the candidate hides the hit; one that
    // doesn't read can't tell.
    let a = covered_at(&hub, Ok(&Ledger::default()), &landed, &tree, &ASKED);
    assert!(is_miss(&a), "{a:?}");
    let a = covered_at(
        &hub,
        Err("it doesn't verify".into()),
        &landed,
        &tree,
        &ASKED,
    );
    assert!(is_unknown(&a), "{a:?}");
}

#[test]
fn a_named_check_the_pass_skipped_or_never_ran_is_a_miss() {
    let hub = github();
    let g = gate(&hub, SIGNER_SHA);
    let run = pr_passes_checking(&hub, &g, &["agents"], Some(&evaluated()));
    assert_eq!(covered(&hub, &ASKED), hit(run));
    assert_eq!(covered(&hub, &["docs"]), hit(run));
    // It skipped one, which its gate doesn't build.
    let a = covered(&hub, &["crates", "agents"]);
    assert!(is_miss(&a), "{a:?}");
    // It never had one.
    let a = covered(&hub, &["crates", "browser"]);
    assert!(is_miss(&a), "{a:?}");
    // Nothing named covers nothing.
    let a = covered(&hub, &[]);
    assert!(is_miss(&a), "{a:?}");
    let a = covered(&hub, &["crates", " "]);
    assert!(is_miss(&a), "{a:?}");

    // Listed is evaluated, not built: a check in both `checks` and
    // `skipped`, which its gate's `build-skip` doesn't name, is a miss too.
    let hub = github();
    pr_passes_checking(&hub, &g, &["agents", "docs"], Some(&evaluated()));
    let a = covered(&hub, &["docs"]);
    assert!(is_miss(&a), "{a:?}");
    assert!(!is_miss(&covered(&hub, &ASKED)));

    // A check its gate doesn't build is no check it ran, whatever its
    // `skipped` leaves out.
    let hub = github();
    pr_passes_checking(&hub, &g, &[], Some(&evaluated()));
    assert!(is_miss(&covered(&hub, &["agents"])));
    assert!(!is_miss(&covered(&hub, &ASKED)));
}

#[test]
fn a_predicate_that_doesnt_say_what_it_ran_covers_nothing() {
    for checks in [
        None,
        Some(json!(null)),
        Some(json!("crates")),
        Some(json!([1])),
    ] {
        let hub = github();
        let g = gate(&hub, SIGNER_SHA);
        pr_passes_checking(&hub, &g, &["agents"], checks.as_ref());
        let a = covered(&hub, &["crates"]);
        assert!(is_miss(&a), "{checks:?}: {a:?}");
    }
}

#[test]
fn one_pass_covers_every_named_check_or_none_does() {
    let hub = github();
    let g = gate(&hub, SIGNER_SHA);
    // Each ran one of the two; together they'd seem to cover both.
    pr_passes_checking(&hub, &g, &["agents", "vm-tests"], Some(&evaluated()));
    pr_passes_checking(&hub, &g, &["agents", "crates"], Some(&evaluated()));
    let a = covered(&hub, &ASKED);
    assert!(is_miss(&a), "{a:?}");
    assert!(!is_miss(&covered(&hub, &["crates"])));
    assert!(!is_miss(&covered(&hub, &["vm-tests"])));
}

#[test]
fn a_pass_on_another_tree_by_another_workflow_or_runner_or_gate_is_a_miss() {
    let tree = |hub: &Hub| hub.tree_at(HEAD);
    let pass = |hub: &Hub, gate: &Value, on: &str, claim: &dyn Fn(&mut Value)| {
        passes_checking(
            hub,
            Ran {
                base: Some(TRUNK),
                commit: HEAD,
                tree: on,
            },
            gate,
            &["agents"],
            Some(&evaluated()),
            claim,
            |s| s,
        )
    };
    // Trunk moved before the PR's last run: it checked another merge.
    let hub = github();
    let other = crate::sim::tree_of(&[HEAD, "a-later-change"]);
    pass(&hub, &gate(&hub, SIGNER_SHA), &other, &|_| {});
    assert!(is_miss(&covered(&hub, &ASKED)));
    // The repository's own workflow attested it, not the machine's signer.
    let hub = github();
    pass(&hub, &gate(&hub, SIGNER_SHA), &tree(&hub), &|c| {
        c["job_workflow_ref"] = json!("Acme/app/.github/workflows/gate.yml@refs/heads/main");
    });
    assert!(is_miss(&covered(&hub, &ASKED)));
    // A runner neither GitHub's nor started fresh for its job.
    let hub = github();
    let run = pass(&hub, &gate(&hub, SIGNER_SHA), &tree(&hub), &|_| {});
    hub.ran_on(run, "shared-runner");
    assert!(is_miss(&covered(&hub, &ASKED)));
    // A gate whose verdict reads more than the tree.
    let hub = github();
    let mut by_commit = gate(&hub, SIGNER_SHA);
    by_commit["source"] = json!("commit");
    pass(&hub, &by_commit, &tree(&hub), &|_| {});
    assert!(is_miss(&covered(&hub, &ASKED)));
    // A gate whose workflow commit doesn't hold the tree it names.
    let hub = github();
    let mut lying = gate(&hub, SIGNER_SHA);
    lying["workflow"]["tree"] = json!(hub.tree_at(PUSH));
    pass(&hub, &lying, &tree(&hub), &|_| {});
    assert!(is_miss(&covered(&hub, &ASKED)));
}

#[test]
fn forged_altered_or_unattested_passes_are_misses() {
    let hub = github();
    let g = gate(&hub, SIGNER_SHA);
    let tree = hub.tree_at(HEAD);
    // A passed check run nothing attested.
    hub.check_run(HEAD, CHECK, "success", None);
    // Its statement changed after it was signed: a check it never had put
    // among those it ran, and a skipped one taken out.
    for change in [
        |s: String| s.replace("\"docs\"", "\"browser\""),
        |s: String| s.replace("\"skipped\":[\"agents\"]", "\"skipped\":[]"),
    ] {
        passes_checking(
            &hub,
            Ran {
                base: Some(TRUNK),
                commit: HEAD,
                tree: &tree,
            },
            &g,
            &["agents"],
            Some(&evaluated()),
            |_| {},
            change,
        );
    }
    // A token that isn't GitHub's signature.
    let run = hub.check_run(HEAD, CHECK, "success", None);
    let s = testing::gate_statement_checking(Some(TRUNK), HEAD, &tree, &g, &[], Some(&evaluated()));
    let forged = token(&claims(REPO, MERGE, run, &s));
    let forged = format!("{}AAAA", &forged[..forged.len() - 4]);
    hub.attest(run, &file(&s, &forged));
    for checks in [&["browser"][..], &["agents"], &["docs"]] {
        let a = covered(&hub, checks);
        assert!(is_miss(&a), "{checks:?}: {a:?}");
    }
}

/// A negative run's predicate has a `checks` of its own: what it built on
/// the negative tree. It's never read as a gate's.
#[test]
fn a_negative_runs_checks_cover_nothing() {
    let hub = github();
    let run = hub.check_run(HEAD, CHECK, "success", None);
    let s = testing::negative_statement(TRUNK, HEAD, "fail");
    assert!(s.contains("\"checks\":[\"crates\"]"), "{s}");
    let mut c = claims(REPO, MERGE, run, &s);
    c["job_workflow_sha"] = json!(SIGNER_SHA);
    hub.attest(run, &file(&s, &token(&c)));
    let a = covered(&hub, &["crates"]);
    assert!(is_miss(&a), "{a:?}");
}

#[test]
fn a_ledger_naming_a_run_github_doesnt_attest_is_a_miss() {
    let hub = Hub::new(REPO, TRUNK);
    let head = "0000000000000000000000000000000000000008";
    let dir = tempfile::tempdir().unwrap();
    let (store, candidate) = gating(&hub, dir.path(), head);
    let ledger = store.ledger();
    let c = ledger.candidate(candidate).unwrap();
    let (commit, tree) = (c.commit.to_string(), c.tree.to_string());
    // The candidate's run says it passed; nothing attests it.
    hub.check_run(&commit, CHECK, "success", None);
    let push = "00000000000000000000000000000000000000c8";
    hub.change(push, TRUNK, head);
    let a = covered_at(&hub, Ok(ledger), push, &tree, &ASKED);
    assert!(is_miss(&a), "{a:?}");
}

#[test]
fn a_commit_that_doesnt_hold_the_tree_is_a_miss() {
    let hub = github();
    let g = gate(&hub, SIGNER_SHA);
    pr_passes_checking(&hub, &g, &["agents"], Some(&evaluated()));
    // GitHub links a commit of another tree to the PR whose pass is on
    // the tree asked about: the pass would be found, and it isn't the
    // commit's.
    let other = "00000000000000000000000000000000000000c2";
    hub.change(other, PUSH, "more");
    hub.link(REPO, other, &[7]);
    assert_ne!(hub.tree_at(other), hub.tree_at(HEAD));
    let a = covered_at(
        &hub,
        Ok(&Ledger::default()),
        other,
        &hub.tree_at(HEAD),
        &ASKED,
    );
    assert!(is_miss(&a), "{a:?}");
    // GitHub has no such commit: as definite a no, told apart by its why.
    let unknown_commit = "00000000000000000000000000000000000000c3";
    let a = covered_at(
        &hub,
        Ok(&Ledger::default()),
        unknown_commit,
        &hub.tree_at(HEAD),
        &ASKED,
    );
    let Answer::Miss { why } = &a else {
        panic!("{a:?}")
    };
    assert!(why.contains("has no commit"), "{why}");
}

#[test]
fn github_not_answering_a_repository_not_named_or_a_configuration_that_doesnt_read_is_unknown() {
    let hub = github();
    let g = gate(&hub, SIGNER_SHA);
    let run = pr_passes_checking(&hub, &g, &["agents"], Some(&evaluated()));
    assert_eq!(covered(&hub, &ASKED), hit(run));
    for call in [
        Call::CommitPulls,
        Call::Pull,
        Call::CheckRuns,
        Call::Job,
        Call::Artifacts,
        Call::Artifact,
        Call::Tree,
        Call::Branch,
        Call::Keys,
    ] {
        hub.fail(call);
        let a = covered(&hub, &ASKED);
        assert!(is_unknown(&a), "{call:?}: {a:?}");
        hub.heal(call);
    }
    assert_eq!(covered(&hub, &ASKED), hit(run));

    let elsewhere = Asked {
        repo: "Acme/elsewhere".parse().unwrap(),
        commit: PUSH.into(),
        tree: hub.tree_at(PUSH),
        checks: names(&ASKED),
    };
    let a = covers(&hub, &hub, Ok(&Ledger::default()), &config(), &elsewhere);
    assert!(is_unknown(&a), "{a:?}");

    let dir = tempfile::tempdir().unwrap();
    let asked = Asked {
        repo: repo(),
        commit: PUSH.into(),
        tree: hub.tree_at(PUSH),
        checks: names(&ASKED),
    };
    let missing = dir.path().join("gate-reuse.json");
    let a = covers_as_configured(&missing, Ok(&Ledger::default()), &asked);
    assert!(is_unknown(&a), "{a:?}");
    std::fs::write(
        &missing,
        r#"{"listen": "127.0.0.1:1", "repos": ["Acme/app"]}"#,
    )
    .unwrap();
    let a = covers_as_configured(&missing, Ok(&Ledger::default()), &asked);
    assert!(is_unknown(&a), "{a:?}");
}

/// `checks` is no part of the gate: the lookup over HTTP matches a pass
/// whose predicate carries it, well formed or not, as one without it.
#[test]
fn a_predicate_carrying_checks_is_the_same_gate_to_the_lookup() {
    for checks in [Some(evaluated()), Some(json!("not a list"))] {
        let hub = github();
        let g = gate(&hub, SIGNER_SHA);
        let run = pr_passes_checking(&hub, &g, &["agents"], checks.as_ref());
        assert_eq!(ask(&hub, &g), hit(run), "{checks:?}");
    }
    let hub = github();
    let g = gate(&hub, SIGNER_SHA);
    let statement =
        |checks| testing::gate_statement_checking(None, PUSH, &hub.tree_at(PUSH), &g, &[], checks);
    let gated_of = |s: String| {
        let attest = conary_core::op::Attest::GithubToken {
            token: token(&claims(REPO, PUSH, 1, &s)),
            statement: s,
        };
        attest::gated(&attest).unwrap()
    };
    let (with, without) = (
        gated_of(statement(Some(&evaluated()))),
        gated_of(statement(None)),
    );
    assert_eq!(with.gate, without.gate);
    assert_eq!(with.skipped, without.skipped);
    assert_eq!((with.checks, without.checks), (Some(evaluated()), None));
}
