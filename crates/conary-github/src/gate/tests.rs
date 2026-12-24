//! Adversarial red-team test suite for the stateless PR merge gate.
//!
//! Every cheat vector must fail closed: always-passing tests, missing negative
//! runs, head-only service checks masquerading as candidate CI, unauthorized
//! outsider approvals on R2, missing R2 judgments, docs-only exemptions on R2
//! or zero-check forks, `.github/`/`AGENTS.md`/`.conary/`/`CODEOWNERS` edits,
//! `r2` label-removal downgrades, self/bot/stale/revoked approvals, cross-app
//! check-name collisions, superseded rerun evidence, equal-timestamp status
//! shadowing, same-second retarget ambiguity, undated queued checks, stale
//! candidate merge parents, skipped CI jobs, moved heads, and fork PRs.

use serde_json::{Value, json};

use conary_core::op::Repo;
use conary_core::policy::{Class, Policy};

use super::*;
use crate::account::Accounts;
use crate::attest::{Trust, service, testing};
use crate::sim::Hub;

const REPO: &str = "owner/repo";
const BASE: &str = "1111111111111111111111111111111111111111";
const FORK: &str = "1111111111111111111111111111111111111111";
const HEAD: &str = "2222222222222222222222222222222222222222";
const OLD_HEAD: &str = "2020202020202020202020202020202020202020";
const OLD_TRUNK: &str = "1010101010101010101010101010101010101010";
const MERGE: &str = "3333333333333333333333333333333333333333";
const STALE_TREE: &str = "4444444444444444444444444444444444444444";

fn repo() -> Repo {
    REPO.parse().unwrap()
}

fn approvers(spec: &str) -> Accounts {
    spec.parse().unwrap()
}

fn trust() -> Trust {
    Trust {
        signers: vec![testing::signer()],
        fresh: Some(crate::sim::FRESH.into()),
        producers: service::Producers::default(),
    }
}

fn default_policy() -> Policy {
    Policy::parse(br#"{"docs": ["^docs/", "(^|/)README\\.md$"], "live": true}"#).unwrap()
}

fn actions_check(id: u64, name: &str, conclusion: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "status": "completed",
        "conclusion": conclusion,
        "html_url": format!("https://github.com/{REPO}/actions/runs/{id}"),
        "started_at": "2026-10-27T11:10:00Z",
        "app": {"slug": "github-actions"},
        "output": {"text": null},
    })
}

fn pr_json(head_repo: &str, labels: &[&str], merge_sha: Option<&str>) -> Value {
    json!({
        "number": 9,
        "state": "open",
        "title": "core: tighten check",
        "body": "fixes bug",
        "user": {"login": "agent", "id": 100, "type": "User"},
        "merged": false,
        "created_at": "2026-10-27T11:00:00Z",
        "updated_at": "2026-10-27T11:15:00Z",
        "merged_at": null,
        "merge_commit_sha": merge_sha,
        "base": {
            "sha": BASE,
            "ref": "main",
            "repo": {"full_name": REPO, "default_branch": "main"},
        },
        "head": {
            "sha": HEAD,
            "ref": "work",
            "repo": {"full_name": head_repo, "default_branch": "main"},
        },
        "labels": labels.iter().map(|n| json!({"name": n})).collect::<Vec<_>>(),
    })
}

fn attest_revision(f: &Hub, run_id: u64, tree: &str, skipped: &[&str]) {
    let predicate = json!({
        "result": "pass",
        "revision": {"base": FORK, "head": HEAD},
        "tree": tree,
        "skipped": skipped,
        "log": {"sha256": "0".repeat(64), "artifact": "gate-log-1"},
    });
    let statement = format!("conary revision v1\n{FORK}\n{HEAD}\n{predicate}\n");
    let mut claims = testing::claims(REPO, MERGE, run_id, &statement);
    claims["event_name"] = json!("pull_request");
    f.attest(run_id, &testing::file(&statement, &testing::token(&claims)));
}

fn attest_negative(f: &Hub, run_id: u64, result: &str) {
    let statement = testing::negative_statement(FORK, HEAD, result);
    let mut claims = testing::claims(REPO, MERGE, run_id, &statement);
    claims["event_name"] = json!("pull_request");
    f.attest(run_id, &testing::file(&statement, &testing::token(&claims)));
}

fn setup_green_r1(files: &[&str]) -> (Hub, String) {
    let f = Hub::new(REPO, BASE);
    f.set_signer(&[testing::SIGNER_SHA]);
    f.change(HEAD, BASE, "pr9");
    f.touch("pr9", files);
    f.put_commit(MERGE, &[BASE, HEAD], true);
    let merge_tree = f.tree_at(MERGE);
    f.put_pulls(REPO, [pr_json(REPO, &[], Some(MERGE))]);
    f.put_checks(
        HEAD,
        json!([
            actions_check(41, "attest / positive", "success"),
            actions_check(42, "attest / negative", "success"),
        ]),
    );
    f.put_statuses(HEAD, json!([]));
    f.put_reviews(REPO, 9, json!([]));
    f.put_timeline_events(REPO, 9, json!([]));
    attest_revision(&f, 41, &merge_tree, &[]);
    attest_negative(&f, 42, "fail");
    (f, merge_tree)
}

#[test]
fn r1_change_with_attested_ci_and_failing_negative_allows_auto_merge() {
    let (f, merge_tree) = setup_green_r1(&["crates/conary-core/src/lib.rs", "tests/new.rs"]);
    let got = evaluate(
        &f,
        &f,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(got.verdict, Verdict::AllowAuto);
    assert_eq!(got.classified.class, Class::R1);
    assert_eq!(got.candidate_tree.as_deref(), Some(merge_tree.as_str()));
    assert_eq!(got.trunk, BASE);
    assert_eq!(got.positive.len(), 1);
    assert_eq!(got.negative.len(), 1);
    assert_eq!(got.negative[0].result, "fail");
    assert!(got.reasons.is_empty());
    assert!(got.markdown().contains("ALLOW (auto-land)"));
}

#[test]
fn always_passing_negative_test_and_missing_negative_are_blocked() {
    let (f, _) = setup_green_r1(&["src/lib.rs", "tests/cheat.rs"]);
    f.put_checks(
        HEAD,
        json!([
            actions_check(41, "attest / positive", "success"),
            actions_check(42, "attest / negative", "failure"),
        ]),
    );
    attest_negative(&f, 42, "pass");
    let cheat = evaluate(
        &f,
        &f,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(cheat.verdict, Verdict::Blocked);
    assert!(cheat.negative.is_empty());

    let (f2, _) = setup_green_r1(&["src/lib.rs", "tests/new.rs"]);
    f2.put_checks(
        HEAD,
        json!([actions_check(41, "attest / positive", "success")]),
    );
    let missing = evaluate(
        &f2,
        &f2,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(missing.verdict, Verdict::Blocked);
    assert!(
        missing
            .reasons
            .iter()
            .any(|r| r.contains("negative-run proof"))
    );
}

/// Regression for Astra P1 #3: a signed `head_tree` service lint pass must
/// never satisfy mandatory candidate-tree CI when `head_tree != candidate_tree`.
#[test]
fn head_only_service_statement_never_satisfies_candidate_tree_ci() {
    let f = Hub::new(REPO, BASE);
    f.set_signer(&[testing::SIGNER_SHA]);
    f.change(HEAD, BASE, "pr9");
    f.touch("pr9", &["src/lib.rs"]);
    // Make candidate merge tree differ from HEAD's tree.
    f.put_commit(MERGE, &[BASE, HEAD], true);
    let head_tree = f.tree_at(HEAD);
    let merge_tree = f.tree_at(MERGE);
    assert_ne!(head_tree, merge_tree);

    let stmt = testing::service_statement(REPO, HEAD, &head_tree, "lint", &"0".repeat(64));
    let signed_text = service::sign(&stmt, &testing::producer_key());
    f.put_pulls(REPO, [pr_json(REPO, &[], Some(MERGE))]);
    f.put_checks(
        HEAD,
        json!([
            {
                "id": 70,
                "name": "lint",
                "status": "completed",
                "conclusion": "success",
                "started_at": "2026-10-27T11:10:00Z",
                "app": {"slug": "remi-service"},
                "output": {"text": signed_text},
            },
            actions_check(42, "attest / negative", "success"),
        ]),
    );
    f.put_statuses(HEAD, json!([]));
    f.put_reviews(REPO, 9, json!([]));
    f.put_timeline_events(REPO, 9, json!([]));
    attest_negative(&f, 42, "none");

    let mut t = trust();
    t.producers = testing::producers(&["lint"]);
    let got = evaluate(
        &f,
        &f,
        &default_policy(),
        &t,
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(got.verdict, Verdict::Blocked);
    assert!(got.positive.is_empty());
}

/// Regression for Astra P1 #4: R2 refuses when no authorized approvers are
/// configured, rejects random read-only GitHub users, requires configured
/// judgment checks bound to candidate merge commit + tree, and unlocks only
/// with an authorized non-author human approval on exact HEAD.
#[test]
fn r2_requires_authorized_approver_and_optional_judgment_bound_to_candidate_tree() {
    let (f, merge_tree) = setup_green_r1(&[".github/workflows/cargo.yml"]);
    // Outsider (id 999) approves HEAD, plus self/bot/stale/revoked reviews.
    f.put_reviews(
        REPO,
        9,
        json!([
            {
                "id": 1,
                "state": "APPROVED",
                "user": {"login": "random-outsider", "id": 999, "type": "User"},
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:20:00Z",
            },
            {
                "id": 2,
                "state": "APPROVED",
                "user": {"login": "agent", "id": 100, "type": "User"},
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:21:00Z",
            },
            {
                "id": 3,
                "state": "APPROVED",
                "user": {"login": "review-bot[bot]", "id": 200, "type": "Bot"},
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:22:00Z",
            },
            {
                "id": 4,
                "state": "APPROVED",
                "user": {"login": "alice", "id": 300, "type": "User"},
                "commit_id": OLD_HEAD,
                "submitted_at": "2026-10-27T11:23:00Z",
            },
            {
                "id": 5,
                "state": "APPROVED",
                "user": {"login": "bob", "id": 301, "type": "User"},
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:24:00Z",
            },
            {
                "id": 6,
                "state": "CHANGES_REQUESTED",
                "user": {"login": "bob", "id": 301, "type": "User"},
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:25:00Z",
            },
        ]),
    );

    // Without configured approvers: fail closed (Blocked).
    let no_cfg = evaluate(
        &f,
        &f,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(no_cfg.verdict, Verdict::Blocked);
    assert!(no_cfg.approvals.is_empty());

    // With authorized approvers `alice:300,bob:301`: outsider 999 still ignored.
    let opts = Options {
        authorized_approvers: approvers("alice:300,bob:301"),
        judgment_checks: vec!["conary/judgment".into()],
        ..Options::default()
    };
    let outsider_only = evaluate(&f, &f, &default_policy(), &trust(), &repo(), 9, &opts).unwrap();
    assert_eq!(outsider_only.verdict, Verdict::Blocked);
    assert!(outsider_only.approvals.is_empty());

    // Alice approves exact HEAD, but required judgment is still missing -> Blocked.
    f.put_reviews(
        REPO,
        9,
        json!([
            {
                "id": 7,
                "state": "APPROVED",
                "user": {"login": "alice", "id": 300, "type": "User"},
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:26:00Z",
            },
        ]),
    );
    let missing_judgment =
        evaluate(&f, &f, &default_policy(), &trust(), &repo(), 9, &opts).unwrap();
    assert_eq!(missing_judgment.verdict, Verdict::Blocked);
    assert_eq!(missing_judgment.approvals.len(), 1);

    // Add trusted service judgment bound to exact (MERGE, merge_tree) -> AllowApproved!
    let jstmt =
        testing::service_statement(REPO, MERGE, &merge_tree, "conary/judgment", &"0".repeat(64));
    let jsigned = service::sign(&jstmt, &testing::producer_key());
    f.put_checks(
        HEAD,
        json!([
            actions_check(41, "attest / positive", "success"),
            actions_check(42, "attest / negative", "success"),
            {
                "id": 43,
                "name": "conary/judgment",
                "status": "completed",
                "conclusion": "success",
                "started_at": "2026-10-27T11:11:00Z",
                "app": {"slug": "remi-judge"},
                "output": {"text": jsigned},
            },
        ]),
    );
    let mut t = trust();
    t.producers = testing::producers(&["conary/judgment"]);
    let approved = evaluate(&f, &f, &default_policy(), &t, &repo(), 9, &opts).unwrap();
    assert_eq!(approved.verdict, Verdict::AllowApproved);
    assert_eq!(approved.judgments.len(), 1);
    assert_eq!(approved.approvals[0].login, "alice");
}

/// Regression for Astra P1 #5: documentation never bypasses evidence
/// requirements—neither for R2-labeled docs nor for zero-check forks.
#[test]
fn docs_never_bypass_attested_evidence_for_r2_or_zero_check_forks() {
    // Zero-check fork touching only docs/ must be Blocked, not AllowAuto.
    let f = Hub::new(REPO, BASE);
    f.set_signer(&[testing::SIGNER_SHA]);
    f.change(HEAD, BASE, "docs9");
    f.touch("docs9", &["docs/guide.md"]);
    f.put_commit(MERGE, &[BASE, HEAD], true);
    f.put_pulls(REPO, [pr_json("outsider/repo", &[], Some(MERGE))]);
    f.put_checks(HEAD, json!([]));
    f.put_statuses(HEAD, json!([]));
    f.put_reviews(REPO, 9, json!([]));
    f.put_timeline_events(REPO, 9, json!([]));

    let fork_docs = evaluate(
        &f,
        &f,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert!(fork_docs.classified.docs);
    assert_eq!(fork_docs.verdict, Verdict::Blocked);

    // R2-labeled docs PR with an authorized approval but zero CI evidence must
    // still be Blocked, never AllowApproved.
    f.put_pulls(REPO, [pr_json(REPO, &["r2"], Some(MERGE))]);
    f.put_reviews(
        REPO,
        9,
        json!([
            {
                "id": 10,
                "state": "APPROVED",
                "user": {"login": "alice", "id": 300, "type": "User"},
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:20:00Z",
            },
        ]),
    );
    let r2_docs_no_ci = evaluate(
        &f,
        &f,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options {
            authorized_approvers: approvers("alice:300"),
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(r2_docs_no_ci.classified.class, Class::R2);
    assert_eq!(r2_docs_no_ci.verdict, Verdict::Blocked);
}

#[test]
fn protected_paths_and_removed_r2_timeline_label_stay_r2() {
    let empty_policy = Policy::parse(b"{}").unwrap();
    let opts = Options {
        authorized_approvers: approvers("alice:300"),
        ..Options::default()
    };
    for path in [
        ".github/workflows/cargo.yml",
        ".conary/policy.json",
        "AGENTS.md",
        "CLAUDE.local.md",
        "CODEOWNERS",
    ] {
        let (f, _) = setup_green_r1(&[path]);
        let got = evaluate(&f, &f, &empty_policy, &trust(), &repo(), 9, &opts).unwrap();
        assert_eq!(got.classified.class, Class::R2, "{path}");
        assert_eq!(got.verdict, Verdict::NeedsHuman, "{path}");
    }

    let (f, _) = setup_green_r1(&["src/lib.rs"]);
    f.put_timeline_events(
        REPO,
        9,
        json!([
            {"event": "labeled", "label": {"name": "R2"}, "created_at": "2026-10-27T11:01:00Z"},
            {"event": "unlabeled", "label": {"name": "R2"}, "created_at": "2026-10-27T11:02:00Z"},
        ]),
    );
    let downgraded = evaluate(&f, &f, &default_policy(), &trust(), &repo(), 9, &opts).unwrap();
    assert_eq!(downgraded.classified.class, Class::R2);
    assert_eq!(downgraded.verdict, Verdict::NeedsHuman);
}

/// Regression for Astra P1 #9: cross-app check-name collisions cannot mask a
/// failure, equal-timestamp newer failing statuses cannot be overwritten by
/// older same-second successes, and a skipped rerun supersedes earlier passes.
#[test]
fn check_inspection_prevents_cross_app_masking_status_inversion_and_superseded_evidence() {
    // 1. Different app posting same-name success with higher id cannot mask a
    //    failing GitHub Actions check.
    let (f, _) = setup_green_r1(&["src/lib.rs"]);
    f.put_checks(
        HEAD,
        json!([
            actions_check(41, "attest / positive", "success"),
            actions_check(42, "attest / negative", "success"),
            actions_check(50, "cargo", "failure"),
            {
                "id": 99,
                "name": "cargo",
                "status": "completed",
                "conclusion": "success",
                "started_at": "2026-10-27T11:12:00Z",
                "app": {"slug": "other-app"},
                "output": {"text": null},
            },
        ]),
    );
    let masked = evaluate(
        &f,
        &f,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(masked.verdict, Verdict::Blocked);
    assert!(
        masked
            .failing_checks
            .iter()
            .any(|c| c.contains("github-actions/cargo"))
    );

    // 2. GitHub returns statuses newest first: a newer failure sharing the
    //    same 1-second timestamp as an older success must stay failing.
    let (f2, _) = setup_green_r1(&["src/lib.rs"]);
    f2.put_statuses(
        HEAD,
        json!([
            {
                "context": "house/title (#9)",
                "state": "failure",
                "created_at": "2026-10-27T11:15:00Z",
            },
            {
                "context": "house/title (#9)",
                "state": "success",
                "created_at": "2026-10-27T11:15:00Z",
            },
        ]),
    );
    let status_inv = evaluate(
        &f2,
        &f2,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(status_inv.verdict, Verdict::Blocked);
    assert!(
        status_inv
            .failing_checks
            .iter()
            .any(|c| c.contains("house/title (#9)"))
    );

    // 3. A skipped rerun of `attest / positive` with a higher id supersedes
    //    the earlier passing run 41; the old run's attestation must NOT count.
    let (f3, _) = setup_green_r1(&["src/lib.rs"]);
    f3.put_checks(
        HEAD,
        json!([
            actions_check(41, "attest / positive", "success"),
            actions_check(42, "attest / negative", "success"),
            actions_check(141, "attest / positive", "skipped"),
        ]),
    );
    let superseded = evaluate(
        &f3,
        &f3,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(superseded.verdict, Verdict::Blocked);
    assert!(superseded.positive.is_empty());
}

/// Regression for Astra P1 #10: same-second retarget ambiguity fails closed,
/// undated queued checks stay pending after retarget, and stale merge-commit
/// parents behind live trunk fail closed.
#[test]
fn retarget_same_second_undated_queued_checks_and_stale_trunk_parents_fail_closed() {
    // 1. Same-second approval at exact retarget timestamp is rejected.
    let (f, _) = setup_green_r1(&[".github/workflows/cargo.yml"]);
    f.put_timeline_events(
        REPO,
        9,
        json!([
            {"event": "base_ref_changed", "created_at": "2026-10-27T11:05:00Z"},
        ]),
    );
    f.put_reviews(
        REPO,
        9,
        json!([
            {
                "id": 1,
                "state": "APPROVED",
                "user": {"login": "alice", "id": 300, "type": "User"},
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:05:00Z",
            },
        ]),
    );
    let same_sec = evaluate(
        &f,
        &f,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options {
            authorized_approvers: approvers("alice:300"),
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(same_sec.verdict, Verdict::NeedsHuman);
    assert!(same_sec.approvals.is_empty());

    // 2. Undated queued check after a retarget must stay pending (Blocked).
    let (f2, _) = setup_green_r1(&["src/lib.rs"]);
    f2.put_timeline_events(
        REPO,
        9,
        json!([
            {"event": "base_ref_changed", "created_at": "2026-10-27T11:05:00Z"},
        ]),
    );
    f2.put_checks(
        HEAD,
        json!([
            actions_check(41, "attest / positive", "success"),
            actions_check(42, "attest / negative", "success"),
            {
                "id": 60,
                "name": "slow-suite",
                "status": "queued",
                "conclusion": null,
                "started_at": null,
                "app": {"slug": "github-actions"},
            },
        ]),
    );
    let queued = evaluate(
        &f2,
        &f2,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(queued.verdict, Verdict::Blocked);
    assert!(
        queued
            .pending_checks
            .iter()
            .any(|c| c.contains("slow-suite"))
    );

    // 3. Candidate merge commit whose parent is OLD_TRUNK instead of live BASE
    //    must fail closed as stale behind trunk.
    let (f3, _) = setup_green_r1(&["src/lib.rs"]);
    f3.put_commit(MERGE, &[OLD_TRUNK, HEAD], true);
    let stale_parent = evaluate(
        &f3,
        &f3,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(stale_parent.verdict, Verdict::Blocked);
    assert!(stale_parent.candidate_tree.is_none());
    assert!(
        stale_parent
            .reasons
            .iter()
            .any(|r| r.contains("stale or does not bind live trunk"))
    );
}

#[test]
fn stale_tree_skipped_checks_and_moved_head_fail_closed() {
    let setup = |tree_override: Option<&str>, skipped: &[&str]| {
        let f = Hub::new(REPO, BASE);
        f.set_signer(&[testing::SIGNER_SHA]);
        f.change(HEAD, BASE, "pr9");
        f.touch("pr9", &["src/lib.rs"]);
        f.put_commit(MERGE, &[BASE, HEAD], true);
        let merge_tree = f.tree_at(MERGE);
        f.put_pulls(REPO, [pr_json(REPO, &[], Some(MERGE))]);
        f.put_checks(
            HEAD,
            json!([
                actions_check(41, "attest / positive", "success"),
                actions_check(42, "attest / negative", "success"),
            ]),
        );
        f.put_statuses(HEAD, json!([]));
        f.put_reviews(REPO, 9, json!([]));
        f.put_timeline_events(REPO, 9, json!([]));
        attest_revision(&f, 41, tree_override.unwrap_or(&merge_tree), skipped);
        attest_negative(&f, 42, "fail");
        f
    };

    let f_stale = setup(Some(STALE_TREE), &[]);
    let stale = evaluate(
        &f_stale,
        &f_stale,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(stale.verdict, Verdict::Blocked);
    assert!(stale.positive.is_empty());

    let f_skipped = setup(None, &["integration"]);
    let skipped = evaluate(
        &f_skipped,
        &f_skipped,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(skipped.verdict, Verdict::Blocked);
    assert!(skipped.positive.is_empty());

    let moved = evaluate(
        &f_stale,
        &f_stale,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options {
            expected_head: Some(OLD_HEAD.into()),
            ..Options::default()
        },
    )
    .unwrap_err();
    assert!(matches!(moved, GateError::Moved { pr: 9, .. }));
}
