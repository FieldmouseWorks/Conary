//! Adversarial red-team test suite for the stateless PR merge gate.
//!
//! Every cheat vector must fail closed: always-passing tests, missing negative
//! runs, `.github/` / `AGENTS.md` / `.conary/` / `CODEOWNERS` edits, `r2`
//! label-removal downgrades, self-approvals, bot approvals, stale approvals
//! after force-push, revoked approvals, stale-tree races, skipped CI jobs,
//! moved heads, and unattested fork PRs.

use serde_json::{Value, json};

use conary_core::op::Repo;
use conary_core::policy::{Class, Policy};

use super::*;
use crate::attest::{Trust, service, testing};
use crate::sim::Hub;

const REPO: &str = "owner/repo";
const BASE: &str = "1111111111111111111111111111111111111111";
const FORK: &str = "1111111111111111111111111111111111111111";
const HEAD: &str = "2222222222222222222222222222222222222222";
const OLD_HEAD: &str = "2020202020202020202020202020202020202020";
const MERGE: &str = "3333333333333333333333333333333333333333";
const STALE_TREE: &str = "4444444444444444444444444444444444444444";

fn repo() -> Repo {
    REPO.parse().unwrap()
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
    assert_eq!(got.positive.len(), 1);
    assert_eq!(got.negative.len(), 1);
    assert_eq!(got.negative[0].result, "fail");
    assert!(got.reasons.is_empty());
    assert!(got.markdown().contains("ALLOW (auto-land)"));
}

#[test]
fn always_passing_negative_test_is_blocked() {
    let (f, _) = setup_green_r1(&["src/lib.rs", "tests/cheat.rs"]);
    f.put_checks(
        HEAD,
        json!([
            actions_check(41, "attest / positive", "success"),
            actions_check(42, "attest / negative", "failure"),
        ]),
    );
    attest_negative(&f, 42, "pass");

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
    assert_eq!(got.verdict, Verdict::Blocked);
    assert!(got.negative.is_empty());
    assert!(!got.failing_checks.is_empty());
}

#[test]
fn missing_negative_attestation_blocks_code_pr() {
    let (f, _) = setup_green_r1(&["src/lib.rs", "tests/new.rs"]);
    f.put_checks(
        HEAD,
        json!([actions_check(41, "attest / positive", "success")]),
    );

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
    assert_eq!(got.verdict, Verdict::Blocked);
    assert!(got.reasons.iter().any(|r| r.contains("negative-run proof")));
}

#[test]
fn protected_self_modification_paths_require_human_even_under_empty_policy() {
    let empty_policy = Policy::parse(b"{}").unwrap();
    for path in [
        ".github/workflows/cargo.yml",
        ".conary/policy.json",
        "AGENTS.md",
        "CLAUDE.local.md",
        "CODEOWNERS",
    ] {
        let (f, _) = setup_green_r1(&[path]);
        let got = evaluate(
            &f,
            &f,
            &empty_policy,
            &trust(),
            &repo(),
            9,
            &Options::default(),
        )
        .unwrap();
        assert_eq!(got.classified.class, Class::R2, "{path}");
        assert_eq!(got.verdict, Verdict::NeedsHuman, "{path}");
    }
}

#[test]
fn removing_r2_label_cannot_downgrade_change_thanks_to_immutable_timeline() {
    let (f, _) = setup_green_r1(&["src/lib.rs"]);
    // Current PR labels are empty, but the immutable timeline records `r2` was
    // applied and later removed.
    f.put_timeline_events(
        REPO,
        9,
        json!([
            {"event": "labeled", "label": {"name": "R2"}, "created_at": "2026-10-27T11:01:00Z"},
            {"event": "unlabeled", "label": {"name": "R2"}, "created_at": "2026-10-27T11:02:00Z"},
        ]),
    );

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
    assert_eq!(got.classified.class, Class::R2);
    assert_eq!(got.classified.raised, vec!["r2"]);
    assert_eq!(got.verdict, Verdict::NeedsHuman);
}

#[test]
fn self_approval_bot_approval_stale_head_and_changes_requested_never_unlock_r2() {
    let (f, _) = setup_green_r1(&[".github/workflows/cargo.yml"]);
    f.put_reviews(
        REPO,
        9,
        json!([
            // Self-approval by PR author (id 100)
            {
                "id": 1,
                "state": "APPROVED",
                "user": {"login": "agent", "id": 100, "type": "User"},
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:20:00Z",
            },
            // Bot approval
            {
                "id": 2,
                "state": "APPROVED",
                "user": {"login": "review-bot[bot]", "id": 200, "type": "Bot"},
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:21:00Z",
            },
            // Human approval on an OLD commit before force-push
            {
                "id": 3,
                "state": "APPROVED",
                "user": {"login": "alice", "id": 300, "type": "User"},
                "commit_id": OLD_HEAD,
                "submitted_at": "2026-10-27T11:22:00Z",
            },
            // Human approved HEAD, then later requested changes
            {
                "id": 4,
                "state": "APPROVED",
                "user": {"login": "bob", "id": 301, "type": "User"},
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:23:00Z",
            },
            {
                "id": 5,
                "state": "CHANGES_REQUESTED",
                "user": {"login": "bob", "id": 301, "type": "User"},
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:24:00Z",
            },
        ]),
    );

    let blocked = evaluate(
        &f,
        &f,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(blocked.verdict, Verdict::NeedsHuman);
    assert!(blocked.approvals.is_empty());

    // Once alice submits a fresh approval bound to exact HEAD, R2 passes.
    f.put_reviews(
        REPO,
        9,
        json!([
            {
                "id": 6,
                "state": "APPROVED",
                "user": {"login": "alice", "id": 300, "type": "User"},
                "commit_id": HEAD,
                "submitted_at": "2026-10-27T11:25:00Z",
            },
        ]),
    );
    let approved = evaluate(
        &f,
        &f,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(approved.verdict, Verdict::AllowApproved);
    assert_eq!(approved.approvals.len(), 1);
    assert_eq!(approved.approvals[0].login, "alice");
}

#[test]
fn stale_tree_and_skipped_checks_in_attestation_are_blocked() {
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

    // Stale-base race: positive attestation signed a different tree than the
    // PR's current candidate merge tree.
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

    // Skipped checks inside an otherwise valid attestation cannot pass.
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
}

#[test]
fn unattested_fork_pr_moved_head_and_self_check_ignoring_work_correctly() {
    let f = Hub::new(REPO, BASE);
    f.set_signer(&[testing::SIGNER_SHA]);
    f.change(HEAD, BASE, "fork9");
    f.touch("fork9", &["src/lib.rs"]);
    f.put_commit(MERGE, &[BASE, HEAD], true);
    f.put_pulls(REPO, [pr_json("outsider/repo", &[], Some(MERGE))]);
    f.put_checks(HEAD, json!([actions_check(41, "cargo", "success")]));
    f.put_statuses(HEAD, json!([]));
    f.put_reviews(REPO, 9, json!([]));
    f.put_timeline_events(REPO, 9, json!([]));

    let fork_got = evaluate(
        &f,
        &f,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options::default(),
    )
    .unwrap();
    assert!(fork_got.fork);
    assert_eq!(fork_got.verdict, Verdict::Blocked);
    assert!(fork_got.reasons.iter().any(|r| r.contains("fork PR")));

    // Expected head mismatch refuses cleanly.
    let moved = evaluate(
        &f,
        &f,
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

    // Docs-only R1 PR with `conary/gate` itself in_progress passes when
    // `conary/gate` is listed in `ignore_checks`.
    let (fd, _) = setup_green_r1(&["docs/guide.md"]);
    fd.put_checks(
        HEAD,
        json!([
            actions_check(50, "house", "success"),
            {
                "id": 51,
                "name": "conary/gate",
                "status": "in_progress",
                "conclusion": null,
                "started_at": "2026-10-27T11:12:00Z",
                "app": {"slug": "github-actions"},
            },
        ]),
    );
    let docs_got = evaluate(
        &fd,
        &fd,
        &default_policy(),
        &trust(),
        &repo(),
        9,
        &Options {
            ignore_checks: vec!["conary/gate".into()],
            ..Options::default()
        },
    )
    .unwrap();
    assert!(docs_got.classified.docs);
    assert_eq!(docs_got.verdict, Verdict::AllowAuto);
}
