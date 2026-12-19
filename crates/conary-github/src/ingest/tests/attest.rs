//! Check-run attestation verification in ingest: trusted CI revisions, repeat
//! sync caching (`trust.holds && stands_for`), append-only upgrade from
//! `attest: None`, fail-closed refusals, and service producer statements.

use super::*;
use crate::attest::{Trust, service, testing};

fn trust_with_signer(producers: service::Producers) -> Trust {
    Trust {
        signers: vec![testing::signer()],
        fresh: Some(crate::sim::FRESH.into()),
        producers,
    }
}

fn ci_config(trust: Option<Trust>) -> Config {
    Config {
        trust,
        ..Config::default()
    }
}

fn actions_check(id: u64, name: &str, text: Option<&str>) -> Value {
    json!({
        "id": id,
        "name": name,
        "status": "completed",
        "conclusion": "success",
        "html_url": format!("https://github.com/{REPO}/actions/runs/{id}"),
        "started_at": "2026-10-27T11:10:00Z",
        "app": {"slug": "github-actions"},
        "output": {"text": text},
    })
}

fn pr_with_merge(head: &str, merge_sha: &str) -> Value {
    let mut p = pr(9, head, "open", false);
    p["merge_commit_sha"] = json!(merge_sha);
    p
}

fn setup_revision_hub() -> (Hub, u64, String) {
    let f = fake();
    f.set_signer(&[testing::SIGNER_SHA]);
    let merge_sha = MERGE;
    f.put_commit(merge_sha, &[BASE, HEAD], true);
    let merge_tree = f.tree_at(merge_sha);
    let run_id = 42;
    f.put_pulls(REPO, [pr_with_merge(HEAD, merge_sha)]);
    f.put_checks(HEAD, json!([actions_check(run_id, "cargo", None)]));
    f.put_statuses(HEAD, json!([]));
    f.put_reviews(REPO, 9, json!([]));
    f.put_comments(REPO, 9, json!([]));
    (f, run_id, merge_tree)
}

fn attest_revision(
    f: &Hub,
    run_id: u64,
    base: &str,
    head: &str,
    tree: &str,
    claims_mod: impl FnOnce(&mut Value),
) {
    let statement = testing::revision_statement(base, head, tree, "pass");
    let mut claims = testing::claims(REPO, MERGE, run_id, &statement);
    claims["event_name"] = json!("pull_request");
    claims_mod(&mut claims);
    f.attest(run_id, &testing::file(&statement, &testing::token(&claims)));
}

fn ci_evidence(store: &Store, change: ChangeId) -> Vec<&conary_core::ledger::Evidence> {
    store
        .ledger()
        .change(change)
        .unwrap()
        .evidence
        .iter()
        .filter(|e| e.kind == CheckKind::Ci)
        .collect()
}

#[test]
fn trusted_pr_revision_attestation_is_recorded_and_repeat_sync_skips_downloads() {
    let (f, run_id, merge_tree) = setup_revision_hub();
    attest_revision(&f, run_id, FORK, HEAD, &merge_tree, |_| {});
    let cfg = ci_config(Some(trust_with_signer(service::Producers::default())));
    let (_dir, mut store) = open();

    // First sync verifies and records `Attest::GithubToken`.
    let got = synced_with(&mut store, &f, &f, &cfg).unwrap();
    assert_eq!(got.len(), 1);
    let change = got[0].change;
    let ev = ci_evidence(&store, change);
    assert_eq!(ev.len(), 1);
    assert!(
        matches!(ev[0].attest, Some(Attest::GithubToken { .. })),
        "expected GithubToken attestation, got {:?}",
        ev[0].attest
    );
    assert!(
        f.count(Call::Artifact) > 0,
        "first sync must verify artifact"
    );

    // Second sync hits `trust.holds && stands_for`: zero artifact downloads, zero new ops.
    let artifacts_before = f.count(Call::Artifact);
    let ops_before = store.ledger().head();
    let got2 = synced_with(&mut store, &f, &f, &cfg).unwrap();
    assert_eq!(got2[0].recorded, 0, "repeat sync must emit zero ops");
    assert_eq!(store.ledger().head(), ops_before);
    assert_eq!(
        f.count(Call::Artifact),
        artifacts_before,
        "repeat sync must make zero artifact downloads"
    );
    assert_eq!(ci_evidence(&store, change).len(), 1);
}

#[test]
fn existing_unattested_evidence_upgrades_once_trust_is_configured() {
    let (f, run_id, merge_tree) = setup_revision_hub();
    attest_revision(&f, run_id, FORK, HEAD, &merge_tree, |_| {});
    let (_dir, mut store) = open();

    // First sync with no trust records `attest: None`.
    let got = synced_with(&mut store, &f, &f, &ci_config(None)).unwrap();
    let change = got[0].change;
    let ev = ci_evidence(&store, change);
    assert_eq!(ev.len(), 1);
    assert!(ev[0].attest.is_none());

    // Second sync with trust upgrades append-only with `Some(Attest::GithubToken)`.
    let cfg = ci_config(Some(trust_with_signer(service::Producers::default())));
    let got2 = synced_with(&mut store, &f, &f, &cfg).unwrap();
    assert_eq!(got2[0].recorded, 1, "upgrade must append exactly one op");
    let ev2 = ci_evidence(&store, change);
    assert_eq!(ev2.len(), 2);
    assert!(ev2[0].attest.is_none());
    assert!(matches!(ev2[1].attest, Some(Attest::GithubToken { .. })));

    // Third sync skips duplicate `attest: None` and makes zero artifact downloads.
    let artifacts_before = f.count(Call::Artifact);
    let got3 = synced_with(&mut store, &f, &f, &cfg).unwrap();
    assert_eq!(got3[0].recorded, 0);
    assert_eq!(f.count(Call::Artifact), artifacts_before);
}

#[test]
fn untrusted_signer_mismatched_tree_and_tampered_token_fail_closed() {
    let cfg = ci_config(Some(trust_with_signer(service::Producers::default())));

    // 1. Untrusted signer workflow.
    let (f, run_id, merge_tree) = setup_revision_hub();
    attest_revision(&f, run_id, FORK, HEAD, &merge_tree, |c| {
        c["job_workflow_ref"] = json!(format!(
            "Evil/ci/.github/workflows/gate.yml@{}",
            testing::SIGNER_SHA
        ));
    });
    let (_dir, mut store) = open();
    let got = pull(&mut store, &f, &f, &cfg, &repo(), 9).unwrap();
    let ev = ci_evidence(&store, got.change);
    assert_eq!(ev.len(), 1);
    assert!(ev[0].attest.is_none(), "untrusted signer must fail closed");

    // 2. Mismatched tree in statement.
    let (f, run_id, _merge_tree) = setup_revision_hub();
    attest_revision(&f, run_id, FORK, HEAD, &"f".repeat(40), |_| {});
    let (_dir, mut store) = open();
    let got = pull(&mut store, &f, &f, &cfg, &repo(), 9).unwrap();
    let ev = ci_evidence(&store, got.change);
    assert_eq!(ev.len(), 1);
    assert!(ev[0].attest.is_none(), "mismatched tree must fail closed");

    // 3. Tampered token signature.
    let (f, run_id, merge_tree) = setup_revision_hub();
    let statement = testing::revision_statement(FORK, HEAD, &merge_tree, "pass");
    let mut claims = testing::claims(REPO, MERGE, run_id, &statement);
    claims["event_name"] = json!("pull_request");
    let mut tok = testing::token(&claims);
    let last = if tok.ends_with('A') { 'B' } else { 'A' };
    tok.pop();
    tok.push(last);
    f.attest(run_id, &testing::file(&statement, &tok));
    let (_dir, mut store) = open();
    let got = pull(&mut store, &f, &f, &cfg, &repo(), 9).unwrap();
    let ev = ci_evidence(&store, got.change);
    assert_eq!(ev.len(), 1);
    assert!(ev[0].attest.is_none(), "tampered token must fail closed");
}

#[test]
fn service_producer_statement_verifies_and_tampered_service_fails_closed_without_ci_fallback() {
    let f = fake();
    f.set_signer(&[testing::SIGNER_SHA]);
    f.put_commit(MERGE, &[BASE, HEAD], true);
    let head_tree = f.tree_at(HEAD);
    let merge_tree = f.tree_at(MERGE);
    let log = "a".repeat(64);
    let stmt = testing::service_statement(REPO, HEAD, &head_tree, "cargo", &log);
    let signed = service::sign(&stmt, &testing::producer_key());
    let run_id = 77;
    f.put_pulls(REPO, [pr_with_merge(HEAD, MERGE)]);
    f.put_checks(HEAD, json!([actions_check(run_id, "cargo", Some(&signed))]));
    f.put_statuses(HEAD, json!([]));
    f.put_reviews(REPO, 9, json!([]));
    f.put_comments(REPO, 9, json!([]));
    // Attach a valid CI attestation too, proving tampered service never falls back to CI.
    attest_revision(&f, run_id, FORK, HEAD, &merge_tree, |_| {});

    let cfg = ci_config(Some(trust_with_signer(testing::producers(&["cargo"]))));
    let (_dir, mut store) = open();
    let got = pull(&mut store, &f, &f, &cfg, &repo(), 9).unwrap();
    let ev = ci_evidence(&store, got.change);
    assert_eq!(ev.len(), 1);
    assert!(
        matches!(ev[0].attest, Some(Attest::Service { .. })),
        "expected Service attestation, got {:?}",
        ev[0].attest
    );

    // Tamper the service statement while keeping the valid CI artifact attached.
    let tampered = signed.replace(&log, &"b".repeat(64));
    f.put_checks(
        HEAD,
        json!([actions_check(run_id, "cargo", Some(&tampered))]),
    );
    let (_dir, mut store2) = open();
    let got2 = pull(&mut store2, &f, &f, &cfg, &repo(), 9).unwrap();
    let ev2 = ci_evidence(&store2, got2.change);
    assert_eq!(ev2.len(), 1);
    assert!(
        ev2[0].attest.is_none(),
        "tampered service statement must fail closed without falling back to CI, got {:?}",
        ev2[0].attest
    );
    assert_eq!(
        f.count(Call::Artifact),
        0,
        "service-statement check run must not fall back to CI artifact downloads"
    );
    assert_eq!(
        crate::cache::Cache::beside(store2.dir())
            .stats()
            .unwrap()
            .attest_misses,
        0,
        "service statements must never be cached as attestation misses"
    );
}

#[test]
fn unattested_pr_check_run_caches_miss_and_repeat_sync_skips_job_and_artifacts() {
    let (f, _run_id, _merge_tree) = setup_revision_hub();
    let cfg = ci_config(Some(trust_with_signer(service::Producers::default())));
    let (_dir, mut store) = open();
    let cache = crate::cache::Cache::beside(store.dir());

    // First sync checks job/artifacts and caches the clean refusal.
    let got = synced_with(&mut store, &f, &f, &cfg).unwrap();
    assert_eq!(got.len(), 1);
    let ev = ci_evidence(&store, got[0].change);
    assert_eq!(ev.len(), 1);
    assert!(ev[0].attest.is_none());
    let jobs_after_first = f.count(Call::Job);
    let artifacts_after_first = f.count(Call::Artifacts);
    assert!(jobs_after_first > 0);
    assert!(artifacts_after_first > 0);
    assert_eq!(cache.stats().unwrap().attest_misses, 1);

    // Second sync hits attest_misses: zero job and artifacts calls.
    let got2 = synced_with(&mut store, &f, &f, &cfg).unwrap();
    assert_eq!(got2[0].recorded, 0);
    assert_eq!(f.count(Call::Job), jobs_after_first);
    assert_eq!(f.count(Call::Artifacts), artifacts_after_first);
}

#[test]
fn changing_trust_signers_or_fresh_invalidates_attest_miss_and_upgrades() {
    let (f, run_id, merge_tree) = setup_revision_hub();
    attest_revision(&f, run_id, FORK, HEAD, &merge_tree, |_| {});
    let other_signer: crate::attest::Signer =
        "Other/repo/.github/workflows/ci.yml".parse().unwrap();
    let untrusted_cfg = ci_config(Some(Trust {
        signers: vec![other_signer],
        fresh: Some(crate::sim::FRESH.into()),
        producers: service::Producers::default(),
    }));
    let (_dir, mut store) = open();
    let cache = crate::cache::Cache::beside(store.dir());

    // First sync under another signer cleanly fails and caches miss.
    let got = synced_with(&mut store, &f, &f, &untrusted_cfg).unwrap();
    let change = got[0].change;
    assert!(ci_evidence(&store, change)[0].attest.is_none());
    assert_eq!(cache.stats().unwrap().attest_misses, 1);

    // Changing trust.signers invalidates miss hash and upgrades attestation.
    let trusted_cfg = ci_config(Some(trust_with_signer(service::Producers::default())));
    let got2 = synced_with(&mut store, &f, &f, &trusted_cfg).unwrap();
    assert_eq!(got2[0].recorded, 1);
    let ev = ci_evidence(&store, change);
    assert_eq!(ev.len(), 2);
    assert!(matches!(ev[1].attest, Some(Attest::GithubToken { .. })));

    // Changing trust.fresh also invalidates miss hash and re-checks.
    let (f2, run_id2, merge_tree2) = setup_revision_hub();
    let statement = testing::revision_statement(FORK, HEAD, &merge_tree2, "pass");
    let mut claims = testing::claims(REPO, MERGE, run_id2, &statement);
    claims["event_name"] = json!("pull_request");
    claims["runner_environment"] = json!("self-hosted");
    f2.attest(
        run_id2,
        &testing::file(&statement, &testing::token(&claims)),
    );
    let (_dir2, mut store2) = open();
    let cache2 = crate::cache::Cache::beside(store2.dir());

    let no_fresh = ci_config(Some(Trust {
        signers: vec![testing::signer()],
        fresh: None,
        producers: service::Producers::default(),
    }));
    let got3 = synced_with(&mut store2, &f2, &f2, &no_fresh).unwrap();
    let change2 = got3[0].change;
    assert!(ci_evidence(&store2, change2)[0].attest.is_none());
    assert_eq!(cache2.stats().unwrap().attest_misses, 1);

    let got4 = synced_with(&mut store2, &f2, &f2, &trusted_cfg).unwrap();
    assert_eq!(got4[0].recorded, 1);
    let ev2 = ci_evidence(&store2, change2);
    assert_eq!(ev2.len(), 2);
    assert!(matches!(ev2[1].attest, Some(Attest::GithubToken { .. })));
}

#[test]
fn changing_merge_commit_tree_invalidates_attest_miss() {
    let (f, _run_id, _merge_tree) = setup_revision_hub();
    let cfg = ci_config(Some(trust_with_signer(service::Producers::default())));
    let (_dir, mut store) = open();
    let cache = crate::cache::Cache::beside(store.dir());

    synced_with(&mut store, &f, &f, &cfg).unwrap();
    let jobs_after_first = f.count(Call::Job);
    assert_eq!(cache.stats().unwrap().attest_misses, 1);

    // Update PR's merge_commit_sha to a commit with a different tree.
    let merge2 = "d".repeat(40);
    f.put_commit(&merge2, &[BASE, HEAD], true);
    f.put_pulls(REPO, [pr_with_merge(HEAD, &merge2)]);

    synced_with(&mut store, &f, &f, &cfg).unwrap();
    assert!(
        f.count(Call::Job) > jobs_after_first,
        "new merge commit tree must re-verify instead of hitting old miss"
    );
    assert_eq!(cache.stats().unwrap().attest_misses, 2);
}

#[test]
fn transient_api_error_never_caches_attest_miss() {
    let (f, run_id, merge_tree) = setup_revision_hub();
    attest_revision(&f, run_id, FORK, HEAD, &merge_tree, |_| {});
    let cfg = ci_config(Some(trust_with_signer(service::Producers::default())));
    let (_dir, mut store) = open();
    let cache = crate::cache::Cache::beside(store.dir());

    f.fail(Call::Job);
    let err = synced_with(&mut store, &f, &f, &cfg).unwrap_err();
    assert!(
        matches!(err, IngestError::Api(_)),
        "expected Api error, got {err}"
    );
    assert_eq!(cache.stats().unwrap().attest_misses, 0);

    f.heal(Call::Job);
    let got = synced_with(&mut store, &f, &f, &cfg).unwrap();
    let ev = ci_evidence(&store, got[0].change);
    assert_eq!(ev.len(), 1);
    assert!(matches!(ev[0].attest, Some(Attest::GithubToken { .. })));
    assert_eq!(cache.stats().unwrap().attest_misses, 0);
}

#[test]
fn service_statement_refusal_via_sync_never_caches_attest_miss() {
    let f = fake();
    f.set_signer(&[testing::SIGNER_SHA]);
    f.put_commit(MERGE, &[BASE, HEAD], true);
    let head_tree = f.tree_at(HEAD);
    let log = "a".repeat(64);
    let stmt = testing::service_statement(REPO, HEAD, &head_tree, "cargo", &log);
    let signed = service::sign(&stmt, &testing::producer_key());
    let tampered = signed.replace(&log, &"b".repeat(64));
    f.put_pulls(REPO, [pr_with_merge(HEAD, MERGE)]);
    f.put_checks(HEAD, json!([actions_check(77, "cargo", Some(&tampered))]));
    f.put_statuses(HEAD, json!([]));
    f.put_reviews(REPO, 9, json!([]));
    f.put_comments(REPO, 9, json!([]));

    let cfg = ci_config(Some(trust_with_signer(testing::producers(&["cargo"]))));
    let (_dir, mut store) = open();
    let got = synced_with(&mut store, &f, &f, &cfg).unwrap();
    assert!(ci_evidence(&store, got[0].change)[0].attest.is_none());
    assert_eq!(
        crate::cache::Cache::beside(store.dir())
            .stats()
            .unwrap()
            .attest_misses,
        0
    );
}
