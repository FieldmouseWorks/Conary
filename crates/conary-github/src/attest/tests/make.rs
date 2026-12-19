use conary_core::op::{Outcome, Repo};
use serde_json::json;

use crate::api::CheckRun;
use crate::attest::make::*;
use crate::attest::testing::{claims, key, signer, token as signed};
use crate::attest::{Attested, Subject, check, skipped};

const COMMIT: &str = "c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0";
const TREE: &str = "7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e";
const BASE: &str = "baba000000000000000000000000000000000000";
const HEAD: &str = "eded000000000000000000000000000000000000";
const RUN: u64 = 41;

fn repo() -> Repo {
    "FieldmouseWorks/remi".parse().unwrap()
}

fn run(conclusion: &str) -> CheckRun {
    CheckRun {
        id: RUN,
        name: "attest".into(),
        status: "completed".into(),
        conclusion: Some(conclusion.into()),
        html_url: None,
        started_at: None,
        check_suite: None,
        output: None,
        app: None,
    }
}

fn log() -> Log {
    Log::of(b"every check passed\n", "gate-log-1")
}

/// The file a job makes for `claim`, signed for as GitHub would sign its
/// token, checked as the verifier checks one.
fn made_and_checked(claim: &Claim, subject: Subject, conclusion: &str) -> Result<Outcome, String> {
    made(claim, subject, conclusion).map(|a| a.result)
}

/// What the verifier reads of the file a job makes for `claim`.
fn made(claim: &Claim, subject: Subject, conclusion: &str) -> Result<Attested, String> {
    let s = statement(claim)?.text();
    let mut c = claims("FieldmouseWorks/remi", COMMIT, RUN, &s);
    assert_eq!(c["aud"], json!(audience(&s)));
    c["event_name"] = json!("pull_request");
    let made = file(&s, &signed(&c));
    check(
        made.as_bytes(),
        &[key()],
        &repo(),
        subject,
        &run(conclusion),
        &[signer()],
    )
    .map(|claimed| claimed.attested)
}

#[test]
fn what_a_job_makes_is_what_the_verifier_reads() {
    let pushed = Claim::Commit {
        commit: COMMIT.into(),
        result: Gate::Pass,
        tree: TREE.into(),
        skipped: Vec::new(),
        log: log(),
    };
    let push = Subject::Commit {
        commit: COMMIT,
        tree: TREE,
        definition: None,
    };
    assert_eq!(
        made_and_checked(&pushed, push, "success"),
        Ok(Outcome::Pass)
    );
    // Its tree is the one asked about, or it's no pass of that commit's.
    let elsewhere = Subject::Commit {
        commit: COMMIT,
        tree: BASE,
        definition: None,
    };
    assert!(
        made_and_checked(&pushed, elsewhere, "success")
            .unwrap_err()
            .contains("ran on tree")
    );
    let commit = |result, skipped: &[&str]| Claim::Commit {
        commit: COMMIT.into(),
        result,
        tree: TREE.into(),
        skipped: skipped.iter().map(|s| (*s).to_owned()).collect(),
        log: log(),
    };
    let failed = commit(Gate::Fail, &[]);
    assert!(
        made_and_checked(&failed, push, "failure")
            .unwrap_err()
            .contains("says fail")
    );
    // A pass that skipped a check is one of those it ran, and names it.
    let skipping = made(&commit(Gate::Pass, &["vm"]), push, "success").unwrap();
    assert_eq!(skipping.result, Outcome::Pass);
    assert_eq!(skipped(&skipping.attest).unwrap(), ["vm"]);

    let pr = Subject::Negative {
        base: BASE,
        head: HEAD,
    };
    let negative = |result, tree: Option<&str>, tests: &[&str]| Claim::Negative {
        base: BASE.into(),
        head: HEAD.into(),
        result,
        tree: tree.map(Into::into),
        tests: tests.iter().map(|t| (*t).to_owned()).collect(),
        checks: if tests.is_empty() {
            Vec::new()
        } else {
            vec!["crates".into()]
        },
        skipped: Vec::new(),
        unrun: Vec::new(),
        log: log(),
    };
    let failed = negative(Negative::Fail, Some(TREE), &["tests/new.rs"]);
    assert_eq!(made_and_checked(&failed, pr, "success"), Ok(Outcome::Fail));
    let none = negative(Negative::None, None, &[]);
    assert_eq!(made_and_checked(&none, pr, "success"), Ok(Outcome::None));
    let passed = negative(Negative::Pass, Some(TREE), &["tests/new.rs"]);
    assert_eq!(made_and_checked(&passed, pr, "failure"), Ok(Outcome::Pass));
    // Never a push's gate, and a negative is never one.
    let push = Subject::Commit {
        commit: HEAD,
        tree: TREE,
        definition: None,
    };
    assert!(made_and_checked(&failed, push, "success").is_err());
}

#[test]
fn a_statement_names_object_ids_and_a_negatives_tree_as_its_result_has_one() {
    let made = statement(&Claim::Revision {
        base: BASE.into(),
        head: HEAD.into(),
        result: Gate::Pass,
        tree: TREE.into(),
        skipped: vec!["agents".into()],
        log: log(),
    })
    .unwrap();
    assert_eq!(
        (made.name, made.predicate_type),
        ("conary-revision", GATE_TYPE)
    );
    let s = made.text();
    let (subject, predicate) = s.split_at(s.find('{').unwrap());
    assert_eq!(
        (subject, &predicate[..predicate.len() - 1]),
        (&made.subject[..], &made.predicate[..])
    );
    assert_eq!(subject, format!("conary revision v1\n{BASE}\n{HEAD}\n"));
    assert!(predicate.ends_with("}\n") && predicate.lines().count() == 1);
    let predicate: serde_json::Value = serde_json::from_str(predicate).unwrap();
    assert_eq!(
        predicate,
        json!({"result": "pass", "revision": {"base": BASE, "head": HEAD}, "tree": TREE,
               "skipped": ["agents"], "log": {"sha256": log().sha256, "artifact": "gate-log-1"}})
    );
    assert_eq!(log().sha256.len(), 64);

    let commit = |commit: &str, tree: &str| Claim::Commit {
        commit: commit.into(),
        result: Gate::Pass,
        tree: tree.into(),
        skipped: Vec::new(),
        log: log(),
    };
    for (c, t) in [
        (&COMMIT.to_uppercase()[..], TREE),
        (COMMIT, "main"),
        ("", TREE),
    ] {
        let why = statement(&commit(c, t)).unwrap_err();
        assert!(why.contains("isn't a lowercase object id"), "{why}");
    }
    let negative = |result, tree: Option<&str>, tests: Vec<String>| Claim::Negative {
        base: BASE.into(),
        head: HEAD.into(),
        result,
        tree: tree.map(Into::into),
        tests,
        checks: Vec::new(),
        skipped: Vec::new(),
        unrun: Vec::new(),
        log: log(),
    };
    assert!(statement(&negative(Negative::None, Some(TREE), Vec::new())).is_err());
    assert!(statement(&negative(Negative::None, None, vec!["tests/a.rs".into()])).is_err());
    assert!(statement(&negative(Negative::Fail, None, Vec::new())).is_err());
    assert!(statement(&negative(Negative::Skipped, Some("x"), Vec::new())).is_err());
    let none = statement(&negative(Negative::None, None, Vec::new())).unwrap();
    assert_eq!(
        (none.name, none.predicate_type),
        ("conary-negative", NEGATIVE_TYPE)
    );
    let none = none.predicate;
    assert!(
        none.contains(r#""result":"none""#) && none.contains(r#""tree":null"#),
        "{none}"
    );
    // The results a job names them by, and nothing else. Why it broke is
    // an error's alone, and no error is without it.
    for (word, why, gate) in [
        ("pass", None, Some(Gate::Pass)),
        ("fail", None, Some(Gate::Fail)),
        ("error", Some("full"), Some(Gate::Error("full".into()))),
        ("error", None, None),
        ("pass", Some("full"), None),
        ("fail", Some("full"), None),
        ("Pass", None, None),
        ("none", None, None),
    ] {
        assert_eq!(Gate::named(word, why).ok(), gate, "{word} {why:?}");
    }
    for (word, why, result) in [
        ("fail", None, Some(Negative::Fail)),
        ("pass", None, Some(Negative::Pass)),
        ("skipped", None, Some(Negative::Skipped)),
        ("none", None, Some(Negative::None)),
        (
            "error",
            Some("base failed"),
            Some(Negative::Error("base failed".into())),
        ),
        ("error", None, None),
        ("fail", Some("base failed"), None),
        ("pass", Some("base failed"), None),
        ("none", Some("base failed"), None),
        ("", None, None),
    ] {
        assert_eq!(Negative::named(word, why).ok(), result, "{word} {why:?}");
    }
}

#[test]
fn a_negative_that_couldnt_tell_is_made_with_why_on_one_line_and_verifies_as_error() {
    let why = "the same check on the base, fails too, so it can't tell";
    let pr = Subject::Negative {
        base: BASE,
        head: HEAD,
    };
    for tree in [Some(TREE.to_owned()), None] {
        let claim = Claim::Negative {
            base: BASE.into(),
            head: HEAD.into(),
            result: Negative::Error(why.into()),
            tree,
            tests: vec!["tests/new.rs".into()],
            checks: vec!["crates".into()],
            skipped: Vec::new(),
            unrun: Vec::new(),
            log: log(),
        };
        let made_pred = statement(&claim).unwrap().predicate;
        assert!(
            made_pred.ends_with(&format!(r#""artifact":"gate-log-1"}},"error":"{why}"}}"#)),
            "{made_pred}"
        );
        let checked = made(&claim, pr, "failure").unwrap();
        assert_eq!(checked.result, Outcome::Error);
        assert_eq!(checked.error.as_deref(), Some(why));
        let wrong = made(&claim, pr, "success").unwrap_err();
        assert!(wrong.contains("check run success"), "{wrong}");
    }
    for bad in ["", "   ", "base\nfailed", "base\rfailed"] {
        let claim = Claim::Negative {
            base: BASE.into(),
            head: HEAD.into(),
            result: Negative::Error(bad.into()),
            tree: None,
            tests: Vec::new(),
            checks: Vec::new(),
            skipped: Vec::new(),
            unrun: Vec::new(),
            log: log(),
        };
        let refused = statement(&claim).unwrap_err();
        assert!(refused.contains("one line"), "{bad:?}: {refused}");
    }
}

#[test]
fn a_gate_that_broke_is_made_with_why_on_one_line_and_never_counts() {
    let why = "couldn't write its log: No space left on device (os error 28)";
    let commit = |why: &str| Claim::Commit {
        commit: COMMIT.into(),
        result: Gate::Error(why.into()),
        tree: TREE.into(),
        skipped: Vec::new(),
        log: log(),
    };
    let revision = |why: &str| Claim::Revision {
        base: BASE.into(),
        head: COMMIT.into(),
        result: Gate::Error(why.into()),
        tree: TREE.into(),
        skipped: Vec::new(),
        log: log(),
    };
    let rev_subject = Subject::Revision {
        base: BASE,
        head: COMMIT,
        tree: TREE,
    };
    for (claim, subject) in [
        (
            commit(why),
            Subject::Commit {
                commit: COMMIT,
                tree: TREE,
                definition: None,
            },
        ),
        (revision(why), rev_subject),
    ] {
        let made = statement(&claim).unwrap().predicate;
        assert!(
            made.ends_with(&format!(r#""artifact":"gate-log-1"}},"error":"{why}"}}"#)),
            "{made}"
        );
        let refused = made_and_checked(&claim, subject, "success").unwrap_err();
        assert!(refused.contains("says error"), "{refused}");
    }
    for bad in ["", "  ", "full\nagain", "full\r"] {
        for claim in [commit(bad), revision(bad)] {
            let refused = statement(&claim).unwrap_err();
            assert!(refused.contains("one line"), "{bad:?}: {refused}");
        }
    }
}
