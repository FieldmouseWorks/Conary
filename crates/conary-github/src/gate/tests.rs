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
use crate::api::{CheckRun, Event, PullRequest, Review, Status};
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
    actions_check_in_suite(id, 1000, name, conclusion)
}

fn actions_check_in_suite(id: u64, suite_id: u64, name: &str, conclusion: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "status": "completed",
        "conclusion": conclusion,
        "html_url": format!("https://github.com/{REPO}/actions/runs/{id}"),
        "started_at": "2026-10-27T11:10:00Z",
        "check_suite": {"id": suite_id},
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
    attest_revision_for_sha(f, run_id, MERGE, tree, skipped);
}

fn attest_revision_for_sha(f: &Hub, run_id: u64, merge_sha: &str, tree: &str, skipped: &[&str]) {
    let predicate = json!({
        "result": "pass",
        "revision": {"base": FORK, "head": HEAD},
        "tree": tree,
        "skipped": skipped,
        "log": {"sha256": "0".repeat(64), "artifact": "gate-log-1"},
    });
    let statement = format!("conary revision v1\n{FORK}\n{HEAD}\n{predicate}\n");
    let mut claims = testing::claims(REPO, merge_sha, run_id, &statement);
    claims["event_name"] = json!("pull_request");
    f.attest(run_id, &testing::file(&statement, &testing::token(&claims)));
}

fn attest_negative(f: &Hub, run_id: u64, result: &str) {
    attest_negative_for_sha(f, run_id, MERGE, result);
}

fn attest_negative_for_sha(f: &Hub, run_id: u64, merge_sha: &str, result: &str) {
    let statement = testing::negative_statement(FORK, HEAD, result);
    let mut claims = testing::claims(REPO, merge_sha, run_id, &statement);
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

    // With authorized approvers `alice:300,bob:301` and NO judgment_checks
    // configured: R2 must still refuse (judgment is mandatory for R2).
    let no_judgment_opts = Options {
        authorized_approvers: approvers("alice:300,bob:301"),
        ..Options::default()
    };
    f.put_reviews(
        REPO,
        9,
        json!([
            {
                "id": 7,
                "state": "APPROVED",
                "user": {"login": "alice", "id": 300, "type": "User"},
                "body": format!("conary-approve: trunk={BASE}"),
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:26:00Z",
            },
        ]),
    );
    let no_judgment = evaluate(
        &f,
        &f,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &no_judgment_opts,
    )
    .unwrap();
    assert_eq!(no_judgment.verdict, Verdict::Blocked);
    assert!(
        no_judgment
            .reasons
            .iter()
            .any(|r| r.contains("--judgment-check"))
    );

    // With configured judgment_checks + authorized approvers AND valid judgment
    // present, outsider/self/bot/stale-head/revoked reviews STILL do not unlock R2!
    let opts = Options {
        authorized_approvers: approvers("alice:300,bob:301"),
        judgment_checks: vec!["conary/judgment".into()],
        ..Options::default()
    };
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
                "check_suite": {"id": 2000},
                "app": {"slug": "remi-judge"},
                "output": {"text": jsigned},
            },
        ]),
    );
    let mut t = trust();
    t.producers = testing::producers(&["conary/judgment"]);

    // Restore regression coverage for outsider/self/bot/stale/revoked WITH
    // configured approvers and passing judgment (Astra Round-3 P2).
    f.put_reviews(
        REPO,
        9,
        json!([
            {
                "id": 1,
                "state": "APPROVED",
                "user": {"login": "random-outsider", "id": 999, "type": "User"},
                "body": format!("conary-approve: trunk={BASE}"),
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:20:00Z",
            },
            {
                "id": 2,
                "state": "APPROVED",
                "user": {"login": "agent", "id": 100, "type": "User"},
                "body": format!("conary-approve: trunk={BASE}"),
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:21:00Z",
            },
            {
                "id": 3,
                "state": "APPROVED",
                "user": {"login": "review-bot[bot]", "id": 200, "type": "Bot"},
                "body": format!("conary-approve: trunk={BASE}"),
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:22:00Z",
            },
            {
                "id": 4,
                "state": "APPROVED",
                "user": {"login": "alice", "id": 300, "type": "User"},
                "body": format!("conary-approve: trunk={BASE}"),
                "commit_id": OLD_HEAD,
                "submitted_at": "2026-10-27T11:23:00Z",
            },
            {
                "id": 5,
                "state": "APPROVED",
                "user": {"login": "bob", "id": 301, "type": "User"},
                "body": format!("conary-approve: trunk={BASE}"),
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:24:00Z",
            },
            {
                "id": 6,
                "state": "CHANGES_REQUESTED",
                "user": {"login": "bob", "id": 301, "type": "User"},
                "body": "fix this",
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:25:00Z",
            },
        ]),
    );
    let invalid_reviews = evaluate(&f, &f, &default_policy(), &t, &repo(), 9, &opts).unwrap();
    assert_eq!(invalid_reviews.verdict, Verdict::NeedsHuman);
    assert!(invalid_reviews.approvals.is_empty());

    // Astra Round-3 P1 #1 & Round-4 P1 #5: approvals naming OLD_TRUNK or
    // ambiguous prose ("Approved only on OLD_TRUNK, not on BASE") or duplicate
    // directives NEVER unlock R2.
    f.commit_response(
        BASE,
        json!({
            "sha": BASE,
            "parents": [],
            "commit": {"committer": {"email": "t@example.invalid", "date": "2026-10-27T10:00:00Z"}},
        }),
    );
    for bad_body in [
        format!("conary-approve: trunk={OLD_TRUNK}"),
        format!("Approved only on {OLD_TRUNK}, not on {BASE}"),
        format!("not conary-approve: trunk={BASE}"),
        format!("conary-approve: trunk={OLD_TRUNK}\nconary-approve: trunk={BASE}"),
    ] {
        f.put_reviews(
            REPO,
            9,
            json!([
                {
                    "id": 8,
                    "state": "APPROVED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": bad_body,
                    "commit_id": HEAD,
                    "submitted_at": "2026-10-27T11:26:00Z",
                },
            ]),
        );
        let rejected = evaluate(&f, &f, &default_policy(), &t, &repo(), 9, &opts).unwrap();
        assert_eq!(rejected.verdict, Verdict::NeedsHuman, "{bad_body}");
        assert!(rejected.approvals.is_empty(), "{bad_body}");
    }

    // Standalone structured `conary-approve: trunk=<BASE>` or
    // `conary-approve: candidate=<MERGE>` unlocks R2.
    for good_body in [
        format!("LGTM.\n\nconary-approve: trunk={BASE}"),
        format!("LGTM.\nconary-approve: candidate={MERGE}"),
    ] {
        f.put_reviews(
            REPO,
            9,
            json!([
                {
                    "id": 9,
                    "state": "APPROVED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": good_body,
                    "commit_id": HEAD,
                    "submitted_at": "2026-10-27T11:27:00Z",
                },
            ]),
        );
        let approved = evaluate(&f, &f, &default_policy(), &t, &repo(), 9, &opts).unwrap();
        assert_eq!(approved.verdict, Verdict::AllowApproved, "{good_body}");
        assert_eq!(approved.judgments.len(), 1);
        assert_eq!(approved.approvals[0].login, "alice");
    }

    // Astra Round-3 P1 #2 & Round-4 P1 #2: R2 Actions evidence (both positive
    // AND negative) whose OIDC token `sha` names an older merge commit must be
    // rejected for R2.
    let make_r2_hub = |pos_sha: &str, neg_sha: &str| {
        let fh = Hub::new(REPO, BASE);
        fh.set_signer(&[testing::SIGNER_SHA]);
        fh.change(HEAD, BASE, "pr9");
        fh.touch("pr9", &[".github/workflows/cargo.yml"]);
        fh.put_commit(MERGE, &[BASE, HEAD], true);
        let tree2 = fh.tree_at(MERGE);
        let jstmt2 =
            testing::service_statement(REPO, MERGE, &tree2, "conary/judgment", &"0".repeat(64));
        let jsigned2 = service::sign(&jstmt2, &testing::producer_key());
        fh.put_pulls(REPO, [pr_json(REPO, &[], Some(MERGE))]);
        fh.put_checks(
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
                    "check_suite": {"id": 2000},
                    "app": {"slug": "remi-judge"},
                    "output": {"text": jsigned2},
                },
            ]),
        );
        fh.put_statuses(HEAD, json!([]));
        fh.put_timeline_events(REPO, 9, json!([]));
        fh.put_reviews(
            REPO,
            9,
            json!([
                {
                    "id": 9,
                    "state": "APPROVED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": format!("conary-approve: trunk={BASE}"),
                    "commit_id": HEAD,
                    "submitted_at": "2026-10-27T11:27:00Z",
                },
            ]),
        );
        attest_revision_for_sha(&fh, 41, pos_sha, &tree2, &[]);
        attest_negative_for_sha(&fh, 42, neg_sha, "fail");
        fh
    };

    let f_old_pos = make_r2_hub(OLD_TRUNK, MERGE);
    let reused_pos = evaluate(
        &f_old_pos,
        &f_old_pos,
        &default_policy(),
        &t,
        &repo(),
        9,
        &opts,
    )
    .unwrap();
    assert_eq!(reused_pos.verdict, Verdict::Blocked);
    assert!(reused_pos.positive.is_empty());

    let f_old_neg = make_r2_hub(MERGE, OLD_TRUNK);
    let reused_neg = evaluate(
        &f_old_neg,
        &f_old_neg,
        &default_policy(),
        &t,
        &repo(),
        9,
        &opts,
    )
    .unwrap();
    assert_eq!(reused_neg.verdict, Verdict::Blocked);
    assert!(reused_neg.negative.is_empty());
}

/// Regression for Astra Round-4 P1 #3 & P1 #4: an unrelated trusted service
/// check (e.g. `review`) signed for exact `(MERGE, merge_tree)` must NOT
/// satisfy mandatory positive CI unless explicitly configured via
/// `positive_checks`, and a signed negative `fail` with `tree: null` / empty
/// `tests`/`checks` / non-empty `unrun` must NOT count as negative proof.
#[test]
fn unrelated_service_check_and_empty_negative_fail_never_allow_auto() {
    let f = Hub::new(REPO, BASE);
    f.set_signer(&[testing::SIGNER_SHA]);
    f.change(HEAD, BASE, "pr9");
    f.touch("pr9", &["src/lib.rs"]);
    f.put_commit(MERGE, &[BASE, HEAD], true);
    let merge_tree = f.tree_at(MERGE);

    let review_stmt =
        testing::service_statement(REPO, MERGE, &merge_tree, "review", &"0".repeat(64));
    let review_signed = service::sign(&review_stmt, &testing::producer_key());
    f.put_pulls(REPO, [pr_json(REPO, &[], Some(MERGE))]);
    f.put_checks(
        HEAD,
        json!([
            {
                "id": 71,
                "name": "review",
                "status": "completed",
                "conclusion": "success",
                "started_at": "2026-10-27T11:10:00Z",
                "check_suite": {"id": 2100},
                "app": {"slug": "remi-service"},
                "output": {"text": review_signed},
            },
            actions_check(42, "attest / negative", "success"),
        ]),
    );
    f.put_statuses(HEAD, json!([]));
    f.put_reviews(REPO, 9, json!([]));
    f.put_timeline_events(REPO, 9, json!([]));
    attest_negative(&f, 42, "fail");

    let mut t = trust();
    t.producers = testing::producers(&["review", "ci-build"]);
    let unconfigured = evaluate(
        &f,
        &f,
        &default_policy(),
        &t,
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(unconfigured.verdict, Verdict::Blocked);
    assert!(unconfigured.positive.is_empty());

    // Explicitly configuring `positive_checks: ["ci-build"]` accepts `ci-build`
    // while still ignoring `review`.
    let build_stmt =
        testing::service_statement(REPO, MERGE, &merge_tree, "ci-build", &"0".repeat(64));
    let build_signed = service::sign(&build_stmt, &testing::producer_key());
    f.put_checks(
        HEAD,
        json!([
            {
                "id": 72,
                "name": "ci-build",
                "status": "completed",
                "conclusion": "success",
                "started_at": "2026-10-27T11:10:00Z",
                "check_suite": {"id": 2101},
                "app": {"slug": "remi-service"},
                "output": {"text": build_signed},
            },
            actions_check(42, "attest / negative", "success"),
        ]),
    );
    let configured = evaluate(
        &f,
        &f,
        &default_policy(),
        &t,
        &repo(),
        9,
        &Options {
            positive_checks: vec!["ci-build".into()],
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(configured.verdict, Verdict::AllowAuto);
    assert_eq!(configured.positive[0].check, "ci-build");

    // Astra Round-5 P1 #2: an Actions revision attestation named `ci-build`
    // must NEVER satisfy a configured mandatory service `positive_check` of
    // the same name when no service statement is present.
    let (f_actions_spoof, merge_tree_spoof) = setup_green_r1(&["src/lib.rs"]);
    f_actions_spoof.put_checks(
        HEAD,
        json!([
            actions_check(41, "ci-build", "success"),
            actions_check(42, "attest / negative", "success"),
        ]),
    );
    attest_revision(&f_actions_spoof, 41, &merge_tree_spoof, &[]);
    let spoofed = evaluate(
        &f_actions_spoof,
        &f_actions_spoof,
        &default_policy(),
        &t,
        &repo(),
        9,
        &Options {
            positive_checks: vec!["ci-build".into()],
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(spoofed.verdict, Verdict::Blocked);
    assert!(
        spoofed
            .reasons
            .iter()
            .any(|r| r.contains("missing required attested service positive check"))
    );

    // Malformed signed negative `fail` (`tree: null`, empty `tests`/`checks`,
    // `unrun: ["tests/new.rs"]`) must be rejected.
    let (f_bad_neg, _) = setup_green_r1(&["src/lib.rs", "tests/new.rs"]);
    f_bad_neg.put_checks(
        HEAD,
        json!([
            actions_check(41, "attest / positive", "success"),
            actions_check(44, "attest / negative", "success"),
        ]),
    );
    let bad_pred = json!({
        "result": "fail",
        "revision": {"base": FORK, "head": HEAD},
        "tree": null,
        "tests": [],
        "checks": [],
        "skipped": [],
        "unrun": ["tests/new.rs"],
        "log": {"sha256": "0".repeat(64), "artifact": "negative-log-1"},
    });
    let bad_stmt = format!("conary negative v1\n{FORK}\n{HEAD}\n{bad_pred}\n");
    let mut bad_claims = testing::claims(REPO, MERGE, 44, &bad_stmt);
    bad_claims["event_name"] = json!("pull_request");
    f_bad_neg.attest(44, &testing::file(&bad_stmt, &testing::token(&bad_claims)));
    let blocked_bad_neg = evaluate(
        &f_bad_neg,
        &f_bad_neg,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(blocked_bad_neg.verdict, Verdict::Blocked);
    assert!(blocked_bad_neg.negative.is_empty());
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
    f.touch(MERGE, &["docs/guide.md"]);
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
        judgment_checks: vec!["conary/judgment".into()],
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
        assert_eq!(got.verdict, Verdict::Blocked, "{path}");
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
    assert_eq!(downgraded.verdict, Verdict::Blocked);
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

    // 3. A skipped rerun of `attest / positive` with a higher id in the same
    //    check suite supersedes the earlier passing run 41; the old run's
    //    attestation must NOT count.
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

    // 4. Two independent GitHub Actions suites with the same job name ("cargo")
    //    must NOT collapse: a higher-id success in suite 2002 cannot mask a
    //    failure in suite 2001.
    let (f4, _) = setup_green_r1(&["src/lib.rs"]);
    f4.put_checks(
        HEAD,
        json!([
            actions_check(41, "attest / positive", "success"),
            actions_check(42, "attest / negative", "success"),
            actions_check_in_suite(50, 2001, "cargo", "failure"),
            actions_check_in_suite(99, 2002, "cargo", "success"),
        ]),
    );
    let cross_suite = evaluate(
        &f4,
        &f4,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(cross_suite.verdict, Verdict::Blocked);
    assert!(
        cross_suite
            .failing_checks
            .iter()
            .any(|c| c.contains("github-actions/cargo"))
    );

    // 5. Astra Round-3 P2: runs missing `check_suite` metadata must never
    //    collapse into `None` and mask an earlier failure.
    let (f5, _) = setup_green_r1(&["src/lib.rs"]);
    f5.put_checks(
        HEAD,
        json!([
            actions_check(41, "attest / positive", "success"),
            actions_check(42, "attest / negative", "success"),
            {
                "id": 50,
                "name": "cargo",
                "status": "completed",
                "conclusion": "failure",
                "started_at": "2026-10-27T11:10:00Z",
                "app": {"slug": "github-actions"},
            },
            {
                "id": 99,
                "name": "cargo",
                "status": "completed",
                "conclusion": "success",
                "started_at": "2026-10-27T11:11:00Z",
                "app": {"slug": "github-actions"},
            },
        ]),
    );
    let suiteless = evaluate(
        &f5,
        &f5,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(suiteless.verdict, Verdict::Blocked);
    assert!(
        suiteless
            .failing_checks
            .iter()
            .any(|c| c.contains("github-actions/cargo"))
    );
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
            judgment_checks: vec!["conary/judgment".into()],
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(same_sec.verdict, Verdict::Blocked);
    assert!(same_sec.approvals.is_empty());

    // 1b. A failing check started in the exact same second as a retarget must
    //     NOT disappear—ambiguous failures still block.
    let (f_ambig, _) = setup_green_r1(&["src/lib.rs"]);
    f_ambig.put_timeline_events(
        REPO,
        9,
        json!([
            {"event": "base_ref_changed", "created_at": "2026-10-27T11:05:00Z"},
        ]),
    );
    f_ambig.put_checks(
        HEAD,
        json!([
            actions_check(41, "attest / positive", "success"),
            actions_check(42, "attest / negative", "success"),
            {
                "id": 61,
                "name": "![img](https://evil.invalid/x.png)",
                "status": "completed",
                "conclusion": "failure",
                "started_at": "2026-10-27T11:05:00Z",
                "check_suite": {"id": 3000},
                "app": {"slug": "github-actions"},
            },
        ]),
    );
    let ambig_fail = evaluate(
        &f_ambig,
        &f_ambig,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(ambig_fail.verdict, Verdict::Blocked);
    assert!(!ambig_fail.failing_checks.is_empty());
    // Markdown image syntax in failing check names must be escaped.
    let md = ambig_fail.markdown();
    assert!(!md.contains("![img]("), "unescaped markdown image: {md}");
    assert!(
        md.contains("\\!\\[img\\]\\("),
        "missing escaped image: {md}"
    );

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

    // 3. Candidate merge commit whose parent is OLD_TRUNK instead of live BASE,
    //    or whose parents are reversed `[HEAD, BASE]`, must fail closed.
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
            .any(|r| r.contains("ordered parents"))
    );

    let (f4, _) = setup_green_r1(&["src/lib.rs"]);
    f4.put_commit(MERGE, &[HEAD, BASE], true);
    let reversed_parents = evaluate(
        &f4,
        &f4,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(reversed_parents.verdict, Verdict::Blocked);
    assert!(reversed_parents.candidate_tree.is_none());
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

/// Regression for Astra P1 #2: final PR re-read must catch concurrent PR close,
/// base branch rename, or `r2` label addition even when all SHAs stay identical.
#[test]
fn final_pr_reread_catches_concurrent_close_retarget_and_r2_label() {
    use std::cell::Cell;
    struct MutateOnSecondPull {
        hub: Hub,
        pulls: Cell<usize>,
        on_second: Box<dyn Fn(&Hub)>,
    }
    impl crate::api::Source for MutateOnSecondPull {
        fn diff(&self, r: &str, b: &str, h: &str) -> Result<String, ApiError> {
            self.hub.diff(r, b, h)
        }
        fn comments(&self, r: &str, p: u64) -> Result<Vec<crate::api::Comment>, ApiError> {
            self.hub.comments(r, p)
        }
        fn compare_commits(
            &self,
            r: &str,
            b: &str,
            h: &str,
        ) -> Result<crate::api::History, ApiError> {
            self.hub.compare_commits(r, b, h)
        }
        fn pull(&self, r: &str, n: u64) -> Result<PullRequest, ApiError> {
            let count = self.pulls.get() + 1;
            self.pulls.set(count);
            if count == 2 {
                (self.on_second)(&self.hub);
            }
            self.hub.pull(r, n)
        }
        fn pulls(&self, r: &str, w: crate::api::Pulls) -> Result<Vec<PullRequest>, ApiError> {
            self.hub.pulls(r, w)
        }
        fn check_runs(&self, r: &str, s: &str) -> Result<Vec<CheckRun>, ApiError> {
            self.hub.check_runs(r, s)
        }
        fn annotations(&self, r: &str, id: u64) -> Result<Vec<crate::api::Annotation>, ApiError> {
            self.hub.annotations(r, id)
        }
        fn statuses(&self, r: &str, s: &str) -> Result<Vec<Status>, ApiError> {
            self.hub.statuses(r, s)
        }
        fn reviews(&self, r: &str, n: u64) -> Result<Vec<Review>, ApiError> {
            self.hub.reviews(r, n)
        }
        fn commit(&self, r: &str, s: &str) -> Result<crate::api::Commit, ApiError> {
            self.hub.commit(r, s)
        }
        fn commit_pulls(&self, r: &str, s: &str) -> Result<Vec<u64>, ApiError> {
            self.hub.commit_pulls(r, s)
        }
        fn timeline(&self, r: &str, n: u64) -> Result<Vec<Event>, ApiError> {
            self.hub.timeline(r, n)
        }
        fn merge_base(&self, r: &str, a: &str, b: &str) -> Result<String, ApiError> {
            self.hub.merge_base(r, a, b)
        }
        fn files(&self, r: &str, b: &str, h: &str) -> Result<conary_core::policy::Paths, ApiError> {
            self.hub.files(r, b, h)
        }
    }

    type Mutation = (&'static str, Box<dyn Fn(&Hub)>);
    let mutations: [Mutation; 4] = [
        ("closed PR", Box::new(|h| h.close(REPO, 9))),
        (
            "changed target branch name",
            Box::new(|h| h.edit_pull(REPO, 9, |p| p["base"]["ref"] = json!("release"))),
        ),
        (
            "concurrent r2 label",
            Box::new(|h| h.label(REPO, 9, &["r2"])),
        ),
        (
            "retargeted away and back",
            Box::new(|h| {
                h.put_timeline_events(
                    REPO,
                    9,
                    json!([{"event": "base_ref_changed", "created_at": "2026-10-27T11:16:00Z"}]),
                );
            }),
        ),
    ];

    for (case, mutate) in mutations {
        let (hub, _) = setup_green_r1(&["src/lib.rs"]);
        let wrapped = MutateOnSecondPull {
            hub,
            pulls: Cell::new(0),
            on_second: mutate,
        };
        let err = evaluate(
            &wrapped,
            &wrapped.hub,
            &default_policy(),
            &trust(),
            &repo(),
            9,
            &Options::default(),
        )
        .unwrap_err();
        assert!(
            matches!(err, GateError::Moved { pr: 9, .. }),
            "{case}: {err}"
        );
    }

    // Astra Round-4 P1 #1: dismissing an approval, adding a failing positive
    // rerun, or adding a pending status during the final PR read must NEVER
    // return an allow verdict.
    let make_approved_r2 = || {
        let (hub, merge_tree) = setup_green_r1(&[".github/workflows/cargo.yml"]);
        let jstmt = testing::service_statement(
            REPO,
            MERGE,
            &merge_tree,
            "conary/judgment",
            &"0".repeat(64),
        );
        let jsigned = service::sign(&jstmt, &testing::producer_key());
        hub.put_checks(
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
                    "check_suite": {"id": 2000},
                    "app": {"slug": "remi-judge"},
                    "output": {"text": jsigned},
                },
            ]),
        );
        hub.put_reviews(
            REPO,
            9,
            json!([
                {
                    "id": 9,
                    "state": "APPROVED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": format!("conary-approve: trunk={BASE}"),
                    "commit_id": HEAD,
                    "submitted_at": "2026-10-27T11:20:00Z",
                },
            ]),
        );
        hub
    };

    let mut t_r2 = trust();
    t_r2.producers = testing::producers(&["conary/judgment"]);
    let r2_opts = Options {
        authorized_approvers: approvers("alice:300"),
        judgment_checks: vec!["conary/judgment".into()],
        ..Options::default()
    };

    // 1. Dismiss authorized approval on second pull -> NeedsHuman.
    let dismissed = MutateOnSecondPull {
        hub: make_approved_r2(),
        pulls: Cell::new(0),
        on_second: Box::new(|h| {
            h.put_reviews(
                REPO,
                9,
                json!([
                    {
                        "id": 9,
                        "state": "DISMISSED",
                        "user": {"login": "alice", "id": 300, "type": "User"},
                        "body": format!("conary-approve: trunk={BASE}"),
                        "commit_id": HEAD,
                        "submitted_at": "2026-10-27T11:20:00Z",
                    },
                ]),
            );
        }),
    };
    let d1 = evaluate(
        &dismissed,
        &dismissed.hub,
        &default_policy(),
        &t_r2,
        &repo(),
        9,
        &r2_opts,
    )
    .unwrap();
    assert_eq!(d1.verdict, Verdict::NeedsHuman);
    assert!(d1.approvals.is_empty());

    // 2. Add failing positive rerun on second pull -> Blocked.
    let rerun_fail = MutateOnSecondPull {
        hub: make_approved_r2(),
        pulls: Cell::new(0),
        on_second: Box::new(|h| {
            let merge_tree = h.tree_at(MERGE);
            let jstmt = testing::service_statement(
                REPO,
                MERGE,
                &merge_tree,
                "conary/judgment",
                &"0".repeat(64),
            );
            let jsigned = service::sign(&jstmt, &testing::producer_key());
            h.put_checks(
                HEAD,
                json!([
                    actions_check(41, "attest / positive", "success"),
                    actions_check(141, "attest / positive", "failure"),
                    actions_check(42, "attest / negative", "success"),
                    {
                        "id": 43,
                        "name": "conary/judgment",
                        "status": "completed",
                        "conclusion": "success",
                        "started_at": "2026-10-27T11:11:00Z",
                        "check_suite": {"id": 2000},
                        "app": {"slug": "remi-judge"},
                        "output": {"text": jsigned},
                    },
                ]),
            );
        }),
    };
    let d2 = evaluate(
        &rerun_fail,
        &rerun_fail.hub,
        &default_policy(),
        &t_r2,
        &repo(),
        9,
        &r2_opts,
    )
    .unwrap();
    assert_eq!(d2.verdict, Verdict::Blocked);

    // 3. Add pending status on second pull -> Blocked.
    let pending_st = MutateOnSecondPull {
        hub: make_approved_r2(),
        pulls: Cell::new(0),
        on_second: Box::new(|h| {
            h.put_statuses(
                HEAD,
                json!([{
                    "context": "deploy/check",
                    "state": "pending",
                    "created_at": "2026-10-27T11:25:00Z",
                }]),
            );
        }),
    };
    let d3 = evaluate(
        &pending_st,
        &pending_st.hub,
        &default_policy(),
        &t_r2,
        &repo(),
        9,
        &r2_opts,
    )
    .unwrap();
    assert_eq!(d3.verdict, Verdict::Blocked);

    // Astra Round-5 P1 #1: rewriting a verified service judgment run's
    // `output.text` to `null` during final revalidation (preserving its ID and
    // `success` conclusion) must fail closed (`Blocked`, never `AllowApproved`).
    let stripped_judgment = MutateOnSecondPull {
        hub: make_approved_r2(),
        pulls: Cell::new(0),
        on_second: Box::new(|h| {
            h.put_checks(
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
                        "check_suite": {"id": 2000},
                        "app": {"slug": "remi-judge"},
                        "output": {"text": null},
                    },
                ]),
            );
        }),
    };
    let d4 = evaluate(
        &stripped_judgment,
        &stripped_judgment.hub,
        &default_policy(),
        &t_r2,
        &repo(),
        9,
        &r2_opts,
    )
    .unwrap();
    assert_eq!(d4.verdict, Verdict::Blocked);
    assert!(d4.judgments.is_empty());

    // Astra Round-5 P1 #4: changing the repository's default branch during
    // final revalidation while the PR still targets the old branch must fail
    // closed (`GateError::Moved`, never `AllowAuto`).
    let (hub_branch, _) = setup_green_r1(&["src/lib.rs"]);
    let moved_default = MutateOnSecondPull {
        hub: hub_branch,
        pulls: Cell::new(0),
        on_second: Box::new(|h| {
            h.edit_pull(REPO, 9, |p| {
                p["base"]["repo"]["default_branch"] = json!("release");
            });
        }),
    };
    let err_default = evaluate(
        &moved_default,
        &moved_default.hub,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap_err();
    assert!(matches!(err_default, GateError::Moved { pr: 9, .. }));

    // Astra Round-6 P1 #1: adding `r2` label during the second `check_runs()`
    // call (after the first final PR check) must STILL be caught as `Moved`,
    // never returning `AllowAuto`.
    struct MutateOnSecondCheckRuns {
        hub: Hub,
        calls: Cell<usize>,
        on_second: Box<dyn Fn(&Hub)>,
    }
    impl crate::api::Source for MutateOnSecondCheckRuns {
        fn diff(&self, r: &str, b: &str, h: &str) -> Result<String, ApiError> {
            self.hub.diff(r, b, h)
        }
        fn comments(&self, r: &str, p: u64) -> Result<Vec<crate::api::Comment>, ApiError> {
            self.hub.comments(r, p)
        }
        fn compare_commits(
            &self,
            r: &str,
            b: &str,
            h: &str,
        ) -> Result<crate::api::History, ApiError> {
            self.hub.compare_commits(r, b, h)
        }
        fn pull(&self, r: &str, n: u64) -> Result<PullRequest, ApiError> {
            self.hub.pull(r, n)
        }
        fn pulls(&self, r: &str, w: crate::api::Pulls) -> Result<Vec<PullRequest>, ApiError> {
            self.hub.pulls(r, w)
        }
        fn check_runs(&self, r: &str, s: &str) -> Result<Vec<CheckRun>, ApiError> {
            let count = self.calls.get() + 1;
            self.calls.set(count);
            if count == 2 {
                (self.on_second)(&self.hub);
            }
            self.hub.check_runs(r, s)
        }
        fn annotations(&self, r: &str, id: u64) -> Result<Vec<crate::api::Annotation>, ApiError> {
            self.hub.annotations(r, id)
        }
        fn statuses(&self, r: &str, s: &str) -> Result<Vec<Status>, ApiError> {
            self.hub.statuses(r, s)
        }
        fn reviews(&self, r: &str, n: u64) -> Result<Vec<Review>, ApiError> {
            self.hub.reviews(r, n)
        }
        fn commit(&self, r: &str, s: &str) -> Result<crate::api::Commit, ApiError> {
            self.hub.commit(r, s)
        }
        fn commit_pulls(&self, r: &str, s: &str) -> Result<Vec<u64>, ApiError> {
            self.hub.commit_pulls(r, s)
        }
        fn timeline(&self, r: &str, n: u64) -> Result<Vec<Event>, ApiError> {
            self.hub.timeline(r, n)
        }
        fn merge_base(&self, r: &str, a: &str, b: &str) -> Result<String, ApiError> {
            self.hub.merge_base(r, a, b)
        }
        fn files(&self, r: &str, b: &str, h: &str) -> Result<conary_core::policy::Paths, ApiError> {
            self.hub.files(r, b, h)
        }
    }

    let (hub_race, _) = setup_green_r1(&["src/lib.rs"]);
    let race_checks = MutateOnSecondCheckRuns {
        hub: hub_race,
        calls: Cell::new(0),
        on_second: Box::new(|h| h.label(REPO, 9, &["r2"])),
    };
    let err_race = evaluate(
        &race_checks,
        &race_checks.hub,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap_err();
    assert!(matches!(err_race, GateError::Moved { pr: 9, .. }));

    // Astra Round-6 P1 #3: missing timestamps on `CHANGES_REQUESTED` must
    // still revoke an earlier approval, and an undated `base_ref_changed`
    // timeline event must fail closed (`Blocked`, never `AllowAuto`).
    let hub_undated_rev = make_approved_r2();
    hub_undated_rev.put_reviews(
        REPO,
        9,
        json!([
            {
                "id": 9,
                "state": "APPROVED",
                "user": {"login": "alice", "id": 300, "type": "User"},
                "body": format!("conary-approve: trunk={BASE}"),
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:20:00Z",
            },
            {
                "id": 10,
                "state": "CHANGES_REQUESTED",
                "user": {"login": "alice", "id": 300, "type": "User"},
                "body": "hold on",
                "commit_id": HEAD,
                "submitted_at": null,
            },
        ]),
    );
    let revoked_undated = evaluate(
        &hub_undated_rev,
        &hub_undated_rev,
        &default_policy(),
        &t_r2,
        &repo(),
        9,
        &r2_opts,
    )
    .unwrap();
    assert_eq!(revoked_undated.verdict, Verdict::NeedsHuman);
    assert!(revoked_undated.approvals.is_empty());

    // Astra Round-7 P1 #1: blank revocation timestamps (`""`, `" "`) and
    // same-second revocations with missing ID (`id: null`) must ALL revoke
    // earlier approvals.
    for (case, rev) in [
        (
            "empty submitted_at",
            json!({
                "id": 10,
                "state": "CHANGES_REQUESTED",
                "user": {"login": "alice", "id": 300, "type": "User"},
                "body": "hold",
                "commit_id": HEAD,
                "submitted_at": "",
            }),
        ),
        (
            "whitespace submitted_at",
            json!({
                "id": 10,
                "state": "CHANGES_REQUESTED",
                "user": {"login": "alice", "id": 300, "type": "User"},
                "body": "hold",
                "commit_id": HEAD,
                "submitted_at": " ",
            }),
        ),
        (
            "same-second missing id",
            json!({
                "id": null,
                "state": "CHANGES_REQUESTED",
                "user": {"login": "alice", "id": 300, "type": "User"},
                "body": "hold",
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:20:00Z",
            }),
        ),
    ] {
        let hub_rev = make_approved_r2();
        hub_rev.put_reviews(
            REPO,
            9,
            json!([
                {
                    "id": 9,
                    "state": "APPROVED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": format!("conary-approve: trunk={BASE}"),
                    "commit_id": HEAD,
                    "submitted_at": "2026-10-27T11:20:00Z",
                },
                rev,
            ]),
        );
        let got = evaluate(
            &hub_rev,
            &hub_rev,
            &default_policy(),
            &t_r2,
            &repo(),
            9,
            &r2_opts,
        )
        .unwrap();
        assert_eq!(got.verdict, Verdict::NeedsHuman, "{case}");
        assert!(got.approvals.is_empty(), "{case}");
    }

    // Astra Round-8 P1 #1: undated/blank (`null`, `""`, `" "`) revocations
    // with a LOWER review ID (8 < 9) must STILL override an approved review in
    // either input order; numeric ID tie-breaking applies only when two
    // present timestamps are equal.
    for (ts_label, bad_ts) in [
        ("null", json!(null)),
        ("empty", json!("")),
        ("spaces", json!(" ")),
    ] {
        let approval = json!({
            "id": 9,
            "state": "APPROVED",
            "user": {"login": "alice", "id": 300, "type": "User"},
            "body": format!("conary-approve: trunk={BASE}"),
            "commit_id": HEAD,
            "submitted_at": "2026-10-27T11:20:00Z",
        });
        let revocation = json!({
            "id": 8,
            "state": "CHANGES_REQUESTED",
            "user": {"login": "alice", "id": 300, "type": "User"},
            "body": "hold",
            "commit_id": HEAD,
            "submitted_at": bad_ts,
        });
        for (order, list) in [
            (
                "approval-first",
                json!([approval.clone(), revocation.clone()]),
            ),
            ("revocation-first", json!([revocation, approval])),
        ] {
            let hub_rev = make_approved_r2();
            hub_rev.put_reviews(REPO, 9, list);
            let got = evaluate(
                &hub_rev,
                &hub_rev,
                &default_policy(),
                &t_r2,
                &repo(),
                9,
                &r2_opts,
            )
            .unwrap();
            assert_eq!(
                got.verdict,
                Verdict::NeedsHuman,
                "lower-id undated revocation ({ts_label}, {order})"
            );
            assert!(
                got.approvals.is_empty(),
                "lower-id undated revocation ({ts_label}, {order})"
            );
        }
    }

    // Astra Round-9 P1 #1: dated `CHANGES_REQUESTED` (ID 7), undated
    // `CHANGES_REQUESTED` (ID 8), then later dated `APPROVED` (ID 9) must
    // STILL return `NeedsHuman` (the undated revocation cannot be dropped by
    // the earlier revocation or overwritten by the later approval).
    {
        let hub_seq = make_approved_r2();
        hub_seq.put_reviews(
            REPO,
            9,
            json!([
                {
                    "id": 7,
                    "state": "CHANGES_REQUESTED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": "earlier block",
                    "commit_id": HEAD,
                    "submitted_at": "2026-10-27T11:18:00Z",
                },
                {
                    "id": 8,
                    "state": "CHANGES_REQUESTED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": "undated block",
                    "commit_id": HEAD,
                    "submitted_at": null,
                },
                {
                    "id": 9,
                    "state": "APPROVED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": format!("conary-approve: trunk={BASE}"),
                    "commit_id": HEAD,
                    "submitted_at": "2026-10-27T11:20:00Z",
                },
            ]),
        );
        let got = evaluate(
            &hub_seq,
            &hub_seq,
            &default_policy(),
            &t_r2,
            &repo(),
            9,
            &r2_opts,
        )
        .unwrap();
        assert_eq!(got.verdict, Verdict::NeedsHuman);
        assert!(got.approvals.is_empty());
    }

    // Astra Round-10 P1 #1: three same-second reviews (`CHANGES_REQUESTED(7)`,
    // `CHANGES_REQUESTED(null)`, `APPROVED(9)`) must return `NeedsHuman` in
    // every order—an ambiguous ID-less revocation at `max_ts` cannot be
    // dropped by an earlier dated revocation.
    for (order, list) in [
        (
            "rev7-revnull-app9",
            json!([
                {
                    "id": 7,
                    "state": "CHANGES_REQUESTED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": "block 1",
                    "commit_id": HEAD,
                    "submitted_at": "2026-10-27T11:20:00Z",
                },
                {
                    "id": null,
                    "state": "CHANGES_REQUESTED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": "block 2",
                    "commit_id": HEAD,
                    "submitted_at": "2026-10-27T11:20:00Z",
                },
                {
                    "id": 9,
                    "state": "APPROVED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": format!("conary-approve: trunk={BASE}"),
                    "commit_id": HEAD,
                    "submitted_at": "2026-10-27T11:20:00Z",
                },
            ]),
        ),
        (
            "rev7-app9-revnull",
            json!([
                {
                    "id": 7,
                    "state": "CHANGES_REQUESTED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": "block 1",
                    "commit_id": HEAD,
                    "submitted_at": "2026-10-27T11:20:00Z",
                },
                {
                    "id": 9,
                    "state": "APPROVED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": format!("conary-approve: trunk={BASE}"),
                    "commit_id": HEAD,
                    "submitted_at": "2026-10-27T11:20:00Z",
                },
                {
                    "id": null,
                    "state": "CHANGES_REQUESTED",
                    "user": {"login": "alice", "id": 300, "type": "User"},
                    "body": "block 2",
                    "commit_id": HEAD,
                    "submitted_at": "2026-10-27T11:20:00Z",
                },
            ]),
        ),
    ] {
        let hub_same = make_approved_r2();
        hub_same.put_reviews(REPO, 9, list);
        let got = evaluate(
            &hub_same,
            &hub_same,
            &default_policy(),
            &t_r2,
            &repo(),
            9,
            &r2_opts,
        )
        .unwrap();
        assert_eq!(got.verdict, Verdict::NeedsHuman, "{order}");
        assert!(got.approvals.is_empty(), "{order}");
    }

    // Astra Round-7 P1 #2: undated (`null` or `""`) failing commit status ahead
    // of an older dated `"success"` in newest-first order must stay `Blocked`.
    for bad_ts in [json!(null), json!(""), json!(" ")] {
        let (hub_st, _) = setup_green_r1(&["src/lib.rs"]);
        hub_st.put_statuses(
            HEAD,
            json!([
                {"context": "build", "state": "failure", "created_at": bad_ts},
                {"context": "build", "state": "success", "created_at": "2026-10-27T11:20:00Z"},
            ]),
        );
        let got = evaluate(
            &hub_st,
            &hub_st,
            &default_policy(),
            &trust(),
            &repo(),
            9,
            &Options::default(),
        )
        .unwrap();
        assert_eq!(got.verdict, Verdict::Blocked, "created_at={bad_ts}");
        assert!(
            got.failing_checks.iter().any(|c| c.contains("build")),
            "created_at={bad_ts}"
        );
    }

    let (hub_undated_retarget, _) = setup_green_r1(&["src/lib.rs"]);
    hub_undated_retarget.put_timeline_events(
        REPO,
        9,
        json!([{"event": "base_ref_changed", "created_at": null}]),
    );
    let undated_retarget = evaluate(
        &hub_undated_retarget,
        &hub_undated_retarget,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(undated_retarget.verdict, Verdict::Blocked);

    // Astra Round-6 P2 #14: a stable PR consistently targeting `release` while
    // default branch stays `main` must return `Ok(Decision { Blocked })`, not
    // `GateError::Moved`.
    let (hub_non_trunk, _) = setup_green_r1(&["src/lib.rs"]);
    hub_non_trunk.edit_pull(REPO, 9, |p| p["base"]["ref"] = json!("release"));
    let non_trunk = evaluate(
        &hub_non_trunk,
        &hub_non_trunk,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(non_trunk.verdict, Verdict::Blocked);
    assert!(
        non_trunk
            .reasons
            .iter()
            .any(|r| r.contains("not the default branch"))
    );

    // Astra Round-11 P1 #1: when trunk renamed `guide.md` -> `AGENTS.md` and
    // the PR edited `guide.md`, `merge_base..head` only lists `guide.md` while
    // `trunk..merge_commit` modifies `AGENTS.md`. The gate must classify the
    // union as R2 (`Blocked`), never R1 `AllowAuto`.
    struct CandidateTouchesAgents(Hub);
    impl crate::api::Source for CandidateTouchesAgents {
        fn diff(&self, r: &str, b: &str, h: &str) -> Result<String, ApiError> {
            self.0.diff(r, b, h)
        }
        fn comments(&self, r: &str, p: u64) -> Result<Vec<crate::api::Comment>, ApiError> {
            self.0.comments(r, p)
        }
        fn compare_commits(
            &self,
            r: &str,
            b: &str,
            h: &str,
        ) -> Result<crate::api::History, ApiError> {
            self.0.compare_commits(r, b, h)
        }
        fn pull(&self, r: &str, n: u64) -> Result<PullRequest, ApiError> {
            self.0.pull(r, n)
        }
        fn pulls(&self, r: &str, w: crate::api::Pulls) -> Result<Vec<PullRequest>, ApiError> {
            self.0.pulls(r, w)
        }
        fn check_runs(&self, r: &str, s: &str) -> Result<Vec<CheckRun>, ApiError> {
            self.0.check_runs(r, s)
        }
        fn annotations(&self, r: &str, id: u64) -> Result<Vec<crate::api::Annotation>, ApiError> {
            self.0.annotations(r, id)
        }
        fn statuses(&self, r: &str, s: &str) -> Result<Vec<Status>, ApiError> {
            self.0.statuses(r, s)
        }
        fn reviews(&self, r: &str, n: u64) -> Result<Vec<Review>, ApiError> {
            self.0.reviews(r, n)
        }
        fn commit(&self, r: &str, s: &str) -> Result<crate::api::Commit, ApiError> {
            self.0.commit(r, s)
        }
        fn commit_pulls(&self, r: &str, s: &str) -> Result<Vec<u64>, ApiError> {
            self.0.commit_pulls(r, s)
        }
        fn timeline(&self, r: &str, n: u64) -> Result<Vec<Event>, ApiError> {
            self.0.timeline(r, n)
        }
        fn merge_base(&self, r: &str, a: &str, b: &str) -> Result<String, ApiError> {
            self.0.merge_base(r, a, b)
        }
        fn files(&self, r: &str, b: &str, h: &str) -> Result<conary_core::policy::Paths, ApiError> {
            if b == BASE && h == MERGE {
                Ok(conary_core::policy::Paths {
                    files: vec![conary_core::policy::Touched {
                        path: "AGENTS.md".into(),
                        from: None,
                    }],
                    cut: false,
                })
            } else {
                self.0.files(r, b, h)
            }
        }
    }

    let (hub_rename, _) = setup_green_r1(&["guide.md"]);
    let wrapped_rename = CandidateTouchesAgents(hub_rename);
    let renamed_r2 = evaluate(
        &wrapped_rename,
        &wrapped_rename.0,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(renamed_r2.classified.class, Class::R2);
    assert_eq!(renamed_r2.verdict, Verdict::Blocked);
}
