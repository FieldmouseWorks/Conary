//! Service-key producer evidence (`docs/ci-attestation.md`, service producer attestations) through the
//! real pass: a proof and a negative a trusted service signed grant
//! permission beside the CI gate's attestation, and nothing altered,
//! unknown or author-controlled does.
use super::flow_pass_case::{Case, REPO};
use super::{TRUNK, head};
use crate::api::Source;
use crate::attest::service::{Statement, sign};
use crate::attest::testing::{self, PRODUCER, author_key, producer_key, producers_file};
use crate::branches::Branches;
use crate::flow::*;
use crate::sim::Call;
use ed25519_dalek::SigningKey;
use serde_json::json;

const PROOF: &str = "proof";

/// What the machine runs as the proof [`PROOF`].
fn recipe() -> Recipe {
    Recipe::Build("checks.tests".into())
}

/// The case, its machine running [`recipe`] as the proof [`PROOF`] and
/// the reviewer clean on its head, with the machine trusting [`PRODUCER`]
/// as `trusted` says, in a producer keys file of its own, read as the
/// configuration's load reads it.
fn case(trusted: &[u8]) -> (Case, tempfile::TempDir) {
    let (c, dir) = unread(trusted);
    let mut c = c;
    c.config.read_files().unwrap();
    (c, dir)
}

/// [`case`], its producer keys file named and not yet read.
fn unread(trusted: &[u8]) -> (Case, tempfile::TempDir) {
    let mut c = Case::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("producers.json");
    std::fs::write(&path, trusted).unwrap();
    c.config.evidence.as_mut().unwrap().producers = Some(path);
    c.config.settings.proofs.insert(PROOF.into(), recipe());
    c.clean_review();
    (c, dir)
}

fn trusted() -> Vec<u8> {
    producers_file(&[(PRODUCER, &producer_key(), &[PROOF, "negative"])])
}

/// A check run on `head` reporting `text`, as a service posts one.
fn post(c: &Case, head: &str, name: &str, conclusion: &str, text: &str) {
    let id = c.hub.run_id();
    c.hub.add_check(
        head,
        json!({"id": id, "name": name, "status": "completed", "conclusion": conclusion,
               "started_at": "2026-11-01T00:00:00Z", "output": {"text": text}}),
    );
}

/// The service's statement that the proof passed on the head, having run
/// what the machine selects, changed by `change` and signed with `key`;
/// changed afterwards, as text, by `tamper`.
fn proof(
    c: &Case,
    key: &SigningKey,
    change: impl FnOnce(&mut Statement),
    tamper: impl FnOnce(String) -> String,
) {
    let tree = Branches::tree(&c.hub, REPO, &head(3)).unwrap();
    let mut s = testing::service_statement(REPO, &head(3), &tree, PROOF, &"0".repeat(64));
    s.definition = Some(recipe_digest(&recipe()));
    change(&mut s);
    post(c, &head(3), PROOF, "success", &tamper(sign(&s, key)));
}

/// The service's negative of the head on its base, its CI one forgotten:
/// its new tests did `result` on the old code.
fn negative(c: &Case, result: &str) {
    for run in c
        .hub
        .checks_on(&head(3))
        .iter()
        .filter(|r| r.name == "negative")
    {
        c.hub.forget_artifacts(Some(run.id));
    }
    let base = c.hub.merge_base(REPO, TRUNK, &head(3)).unwrap();
    let mut s =
        testing::service_statement(REPO, &head(3), &"7".repeat(40), "negative", &"0".repeat(64));
    s.revision.base = Some(base);
    s.result = result.into();
    let conclusion = if result == "pass" {
        "failure"
    } else {
        "success"
    };
    post(
        c,
        &head(3),
        "negative",
        conclusion,
        &sign(&s, &producer_key()),
    );
}

fn landed(c: &Case) -> bool {
    c.hub.pull(REPO, 3).unwrap().is_merged()
}

/// A pass on `c` whose proof's run says nothing of it: the proof reads
/// pending, so the decision is the proof's own work (preparing it, or
/// waiting on a model-run check), never the landing gate, and nothing lands.
fn unproved(c: &mut Case, why: &str) {
    c.config.plugins.proof = Some(super::flow_pass_case::example());
    let reports = c.pass(jobs::now(), false);
    let next = reports[0].next.as_ref().unwrap();
    assert!(
        next.step == Step::Prepare || next.description.contains("model-run check"),
        "{why}: {next:?}"
    );
    pending(c, why);
}

fn pending(c: &Case, why: &str) {
    let settled = c.hub.statuses(REPO, &head(3)).unwrap();
    let settled = settled.iter().find(|s| s.context == SETTLED).unwrap();
    assert_eq!(settled.state, "pending", "{why}");
    assert_eq!(c.hub.count(Call::Land), 0, "{why}");
    assert!(!landed(c), "{why}");
}

#[test]
fn a_trusted_services_proof_and_negative_grant_permission_beside_ci() {
    let (c, _keys) = case(&trusted());
    proof(&c, &producer_key(), |_| {}, |t| t);
    negative(&c, "fail");
    let reports = c.pass(jobs::now(), false);
    assert_eq!(reports[0].error, None);
    assert!(landed(&c), "{:?}", reports[0].next);
}

#[test]
fn altered_unknown_or_author_controlled_service_evidence_cannot_grant_permission() {
    let other = "4".repeat(40);
    type Change = Box<dyn FnOnce(&mut Statement)>;
    type Tamper = Box<dyn FnOnce(String) -> String>;
    let keep: fn() -> Tamper = || Box::new(|t| t);
    let cases: Vec<((&str, &str), SigningKey, Change, Tamper)> = vec![
        (
            ("a result altered after signing", "signature doesn't verify"),
            producer_key(),
            Box::new(|s| s.result = "fail".into()),
            Box::new(|t| t.replacen(r#""result":"fail""#, r#""result":"pass""#, 1)),
        ),
        (
            ("another revision", "its statement is about 4444"),
            producer_key(),
            Box::new({
                let other = other.clone();
                move |s| s.revision.head = other
            }),
            keep(),
        ),
        (
            ("another tree", "it ran on tree 4444"),
            producer_key(),
            Box::new({
                let other = other.clone();
                move |s| s.tree = Some(other)
            }),
            keep(),
        ),
        (
            ("an unknown key", "doesn't trust"),
            SigningKey::from_bytes(&[11; 32]),
            Box::new(|_| {}),
            keep(),
        ),
        (
            (
                "the author's own key, naming the trusted producer",
                "doesn't trust",
            ),
            author_key(),
            Box::new(|s| s.producer = PRODUCER.into()),
            keep(),
        ),
        (
            (
                "the author naming itself the producer",
                "its key is remi-reviewer's",
            ),
            producer_key(),
            Box::new(|s| s.producer = "owner".into()),
            keep(),
        ),
    ];
    for ((why, says), key, change, tamper) in cases {
        let (mut c, _keys) = case(&trusted());
        proof(&c, &key, change, tamper);
        negative(&c, "fail");
        // A statement for this head that the reader can hold is the
        // proof's word, and only the landing gate asks its tree.
        if why != "another tree" {
            unproved(&mut c, why);
            continue;
        }
        let reports = c.pass(jobs::now(), false);
        let next = reports[0].next.as_ref().unwrap();
        assert_eq!(next.step, Step::Wait { until: None }, "{why}");
        assert!(
            next.description.contains(says),
            "{why}: {}",
            next.description
        );
        pending(&c, why);
    }
}

#[test]
fn a_services_judgment_counts_only_for_its_exact_receipt() {
    for (why, exact) in [
        ("its exact receipt", true),
        ("a log of another judgment", false),
    ] {
        let file = producers_file(&[(
            PRODUCER,
            &producer_key(),
            &[PROOF, "negative", "conary/judgment"],
        )]);
        let (c, _keys) = case(&file);
        proof(&c, &producer_key(), |_| {}, |t| t);
        negative(&c, "fail");
        // The judge's issuance, its receipt signed by the service alone.
        let basis = c.judgment(1, Judgment::Pass, false);
        let revision = Revision::from(&c.hub.pull(REPO, 3).unwrap());
        let receipt = judgment_receipt_by(
            &revision,
            1,
            Some(Judgment::Pass),
            Some(&super::judge_provenance()),
            Some(&basis),
        );
        let log = if exact {
            receipt_digest(&receipt)
        } else {
            receipt_digest(b"another judgment")
        };
        let tree = Branches::tree(&c.hub, REPO, &head(3)).unwrap();
        let s = testing::service_statement(REPO, &head(3), &tree, "conary/judgment", &log);
        post(
            &c,
            &head(3),
            "conary/judgment",
            "success",
            &sign(&s, &producer_key()),
        );
        let reports = c.pass(jobs::now(), false);
        if exact {
            assert_eq!(reports[0].error, None, "{why}");
            assert!(landed(&c), "{why}: {:?}", reports[0].next);
        } else {
            let next = reports[0].next.as_ref().unwrap();
            assert!(
                next.description.contains("does not bind this exact result"),
                "{why}: {}",
                next.description
            );
            pending(&c, why);
        }
    }
}

#[test]
fn service_evidence_counts_only_under_the_machines_own_producer_keys() {
    // A producer the machine trusts for negatives alone signs no proof.
    let negatives_only = producers_file(&[(PRODUCER, &producer_key(), &["negative"])]);
    // An author's key the machine doesn't list counts for nothing, even
    // beside the trusted one.
    let unlisted = trusted();
    for (why, file, key) in [
        ("out of its scope", negatives_only, producer_key()),
        ("unlisted", unlisted, author_key()),
    ] {
        let (c, _keys) = case(&file);
        proof(&c, &key, |_| {}, |t| t);
        negative(&c, "fail");
        c.pass(jobs::now(), false);
        pending(&c, why);
    }
    // No producer keys, or a file that names none: no service counts.
    let (mut c, _keys) = case(&trusted());
    c.config.evidence.as_mut().unwrap().producers = None;
    c.config.read_files().unwrap();
    proof(&c, &producer_key(), |_| {}, |t| t);
    negative(&c, "fail");
    c.pass(jobs::now(), false);
    pending(&c, "none configured");
    let (c, _keys) = case(b"[]");
    proof(&c, &producer_key(), |_| {}, |t| t);
    negative(&c, "fail");
    c.pass(jobs::now(), false);
    pending(&c, "an empty file");
    // A named file that isn't a producer keys file trusts nobody either:
    // what needs a producer's word waits on why.
    let (c, _keys) = case(b"not json");
    proof(&c, &producer_key(), |_| {}, |t| t);
    negative(&c, "fail");
    c.pass(jobs::now(), false);
    pending(&c, "an invalid file");
}

/// A producers file named `trusted` holds, or none there when `None`: the
/// machine's configuration read as its load reads it.
fn keys_file(c: &mut Case, trusted: Option<&[u8]>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("producers.json");
    if let Some(trusted) = trusted {
        std::fs::write(&path, trusted).unwrap();
    }
    c.config.evidence.as_mut().unwrap().producers = Some(path);
    c.config.read_files().unwrap();
    dir
}

#[test]
fn producer_keys_that_dont_read_hold_only_what_needs_them() {
    for (why, file, says) in [
        (
            "unreadable",
            None,
            "producer keys don't read: the file can't be read (entity not found)",
        ),
        (
            "invalid",
            Some(&b"not json"[..]),
            "producer keys don't read: the file isn't a producer keys file",
        ),
    ] {
        // A PR at its proof stage waits on why, named, and no proof starts:
        // one that could never read green would be wasted machine time.
        let mut c = Case::new();
        c.clean_review();
        c.config.plugins.proof = Some(super::flow_pass_case::example());
        c.config.settings.proofs.insert(PROOF.into(), recipe());
        let _keys = keys_file(&mut c, file);
        let reports = c.pass(jobs::now(), false);
        let next = reports[0].next.as_ref().unwrap();
        assert_eq!(
            (next.stage, next.step.clone()),
            (Stage::None, Step::Wait { until: None }),
            "{why}"
        );
        assert!(
            next.degraded.iter().any(|d| d.what
                == Degraded::Lookup {
                    check: PROOF.into()
                }
                && d.why == says),
            "{why}: {:?}",
            next.degraded
        );
        assert!(
            next.description.contains(says),
            "{why}: {}",
            next.description
        );
        assert!(c.record().jobs.is_empty(), "{why}");
        pending(&c, why);

        // A PR whose repository needs no producer's word is decided as it
        // is with keys that read.
        let decided = |file: Option<&[u8]>| {
            let mut c = Case::new();
            c.clean_review();
            c.config.evidence.as_mut().unwrap().require.clear();
            let _keys = keys_file(&mut c, file);
            let next = c.pass(jobs::now(), true)[0].next.clone().unwrap();
            (next.stage, next.step, next.description, next.degraded)
        };
        assert_eq!(decided(file), decided(Some(&trusted())), "{why}");
    }
}

#[test]
fn a_services_negative_must_say_the_new_tests_failed_on_the_old_code() {
    let (c, _keys) = case(&trusted());
    proof(&c, &producer_key(), |_| {}, |t| t);
    negative(&c, "pass");
    c.pass(jobs::now(), false);
    pending(&c, "a passing negative");
}

/// The case, its machine running `recipe` as the proof [`PROOF`] instead,
/// with a failing negative.
fn proving(recipe: &Recipe) -> (Case, tempfile::TempDir) {
    let (mut c, keys) = case(&trusted());
    c.config
        .settings
        .proofs
        .insert(PROOF.into(), recipe.clone());
    negative(&c, "fail");
    (c, keys)
}

/// The proof's pass on the head, as the service signed it, having run
/// what `definition` defines.
fn proved(c: &Case, definition: Option<String>) {
    proved_as(c, PROOF, definition);
}

/// [`proved`], for the check spelled `name`.
fn proved_as(c: &Case, name: &str, definition: Option<String>) {
    let tree = Branches::tree(&c.hub, REPO, &head(3)).unwrap();
    let mut s = testing::service_statement(REPO, &head(3), &tree, name, &"0".repeat(64));
    s.definition = definition;
    post(c, &head(3), name, "success", &sign(&s, &producer_key()));
}

#[test]
fn a_services_proof_counts_only_for_the_recipe_the_machine_selects() {
    let run = |cmd: &str| Recipe::Run(vec!["sh".into(), "-c".into(), cmd.into()]);
    for (now, before) in [
        (
            Recipe::Build("checks.tests".into()),
            Recipe::Build("checks.fmt".into()),
        ),
        (run("make test"), run("true")),
        (
            Recipe::Job("prove the tests".into()),
            Recipe::Job("say yes".into()),
        ),
        (run("make test"), Recipe::Job("make test".into())),
    ] {
        let why = format!("{now:?} after {before:?}");
        // The same check's name, another definition: what the service ran
        // isn't what the machine selects now.
        let (mut c, _keys) = proving(&now);
        proved(&c, Some(recipe_digest(&before)));
        unproved(&mut c, &why);
        // Signed for no definition at all, it says nothing of this one.
        let (c, _keys) = proving(&now);
        proved(&c, None);
        c.pass(jobs::now(), false);
        pending(&c, &format!("{why}, undefined"));
        // Signed for the one it selects, it counts.
        let (c, _keys) = proving(&now);
        proved(&c, Some(recipe_digest(&now)));
        let reports = c.pass(jobs::now(), false);
        assert_eq!(reports[0].error, None, "{why}");
        assert!(landed(&c), "{why}: {:?}", reports[0].next);
    }
}

#[test]
fn a_ci_attestation_cannot_prove_a_check_the_machine_defines() {
    let recipe = Recipe::Build("checks.tests".into());
    let (mut c, _keys) = proving(&recipe);
    // CI's statement names no recipe, so it can't say it ran this one:
    // it's no producer's word on the proof.
    c.sign_check(&head(3), PROOF, None);
    unproved(&mut c, "a CI pass of a defined proof");
}

#[test]
fn an_unsigned_spelling_beside_the_producers_signed_pass_changes_nothing() {
    // GitHub's check names ignore case, so `Proof` and `proof` both name
    // the proof. Each signed spelling is the producer's word and counts;
    // an unsigned run of another spelling, posted after the signed pass by
    // anyone, says nothing of the proof and doesn't hold its landing.
    let recipe = Recipe::Build("checks.tests".into());
    let definition = Some(recipe_digest(&recipe));
    for both in [false, true] {
        let file = producers_file(&[(PRODUCER, &producer_key(), &["negative", PROOF, "Proof"])]);
        let (mut c, _keys) = case(&file);
        c.config
            .settings
            .proofs
            .insert(PROOF.into(), recipe.clone());
        negative(&c, "fail");
        proved_as(&c, "Proof", definition.clone());
        if both {
            proved_as(&c, PROOF, definition.clone());
        } else {
            post(&c, &head(3), PROOF, "success", "");
        }
        let reports = c.pass(jobs::now(), false);
        assert_eq!(reports[0].error, None, "both signed: {both}");
        assert!(landed(&c), "both signed: {both}: {:?}", reports[0].next);
    }
}

/// The purposes of the work this PR's record holds, in the order it
/// started.
fn started(c: &Case) -> Vec<String> {
    c.record()
        .jobs
        .into_iter()
        .map(|w| format!("{:?}", w.purpose))
        .collect()
}

#[test]
fn a_status_under_a_proofs_name_is_no_proof() {
    // A status of the proof's name, whatever it says (an earlier lander's
    // verdict, or anyone's with status write), neither passes, fails nor
    // runs the proof: the producer prepares and runs it once, and the PR
    // lands on the producer's attested run.
    for state in ["success", "failure", "error", "pending"] {
        let (mut c, _keys) = case(&trusted());
        c.config.plugins.proof = Some(super::flow_pass_case::example());
        negative(&c, "fail");
        c.hub
            .post_status(&head(3), json!({"context": PROOF, "state": state}));
        let now = jobs::now();
        let step = |at| c.pass(at, false)[0].next.as_ref().unwrap().step.clone();
        assert_eq!(step(now), Step::Prepare, "{state}");
        c.run_worker();
        assert_eq!(step(now + 1), Step::Prove, "{state}");
        c.run_worker();
        // Proved, its producer's run not on the head yet: nothing starts
        // again.
        let waiting = step(now + 2);
        assert!(
            !matches!(waiting, Step::Prepare | Step::Prove),
            "{state}: {waiting:?}"
        );
        let once = ["Prepare", "Proof"].map(String::from);
        assert_eq!(started(&c), once, "{state}");
        proved(&c, Some(recipe_digest(&recipe())));
        let reports = c.pass(now + 3, false);
        assert_eq!(reports[0].error, None, "{state}");
        assert!(landed(&c), "{state}: {:?}", reports[0].next);
        assert_eq!(started(&c), once, "{state}");
    }
}

#[test]
fn a_pass_refuses_a_proof_named_after_a_context_the_flow_keeps() {
    // The train's status under a proof's name would go unread, its failure
    // with it: no pass runs on such settings.
    for name in ["conary/train", "Review-Settled"] {
        let (mut c, _keys) = case(&trusted());
        c.config.settings.proofs.insert(name.into(), recipe());
        let pass = Pass {
            config: &c.config,
            policy: &c.policy,
            root: c.dir.path(),
            launcher: &c.deferred,
            now: jobs::now(),
            dry_run: true,
            ledger: None,
        };
        let err = pass
            .run(&c.hub, &REPO.parse().unwrap(), None, None)
            .unwrap_err();
        assert!(err.to_string().contains("settings.proofs"), "{name}: {err}");
    }
}

#[test]
fn another_apps_run_of_a_proofs_name_is_no_proof_and_the_producers_runs_start_it_once() {
    // A run of the proof's name with no producer's statement, whatever it
    // concluded, neither passes nor fails the proof: the producer prepares
    // and runs it, once, and the PR lands on its signed pass with the
    // stand-in still on the head.
    for concluded in ["failure", "success"] {
        let (mut c, _keys) = case(&trusted());
        c.config.plugins.proof = Some(super::flow_pass_case::example());
        negative(&c, "fail");
        post(&c, &head(3), PROOF, concluded, "");
        let now = jobs::now();
        let step = |at| c.pass(at, false)[0].next.as_ref().unwrap().step.clone();
        assert_eq!(step(now), Step::Prepare, "{concluded}");
        c.run_worker();
        assert_eq!(step(now + 1), Step::Prove, "{concluded}");
        // The producer's own run, as it starts: in progress, signing
        // nothing yet, so it says nothing of the proof either.
        let id = c.hub.run_id();
        c.hub.add_check(
            &head(3),
            json!({"id": id, "name": PROOF, "status": "in_progress", "conclusion": null}),
        );
        c.run_worker();
        let waiting = step(now + 2);
        assert!(
            !matches!(waiting, Step::Prepare | Step::Prove),
            "{concluded}: {waiting:?}"
        );
        let once = ["Prepare", "Proof"].map(String::from);
        assert_eq!(started(&c), once, "{concluded}");
        proved(&c, Some(recipe_digest(&recipe())));
        let reports = c.pass(now + 3, false);
        assert_eq!(reports[0].error, None, "{concluded}");
        assert!(landed(&c), "{concluded}: {:?}", reports[0].next);
        assert_eq!(started(&c), once, "{concluded}");
    }
}
