use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use super::testing::{
    KID, SIGNER, SIGNER_SHA, claims, file, key, negative_statement, revision_statement, signer,
    statement, token, token_with, zipped,
};
use super::*;
use crate::api::CheckSuite;

const COMMIT: &str = "c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0";
const TREE: &str = "7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e";
const RUN: u64 = 41;
const PUSH: Subject = Subject::Commit {
    commit: COMMIT,
    tree: TREE,
    definition: None,
};

fn repo() -> Repo {
    "FieldmouseWorks/remi".parse().unwrap()
}

fn run(conclusion: &str) -> CheckRun {
    CheckRun {
        id: RUN,
        name: "check / check".into(),
        status: "completed".into(),
        conclusion: Some(conclusion.into()),
        html_url: Some(format!(
            "https://github.com/FieldmouseWorks/remi/actions/runs/9/job/{RUN}"
        )),
        started_at: None,
        check_suite: Some(CheckSuite { id: 3 }),
        output: None,
        app: None,
    }
}

/// The job's statement and its claims, as GitHub would give them for a
/// pass on the candidate.
fn honest() -> (String, Value) {
    let s = statement(COMMIT, TREE, "pass");
    let c = claims("FieldmouseWorks/remi", COMMIT, RUN, &s);
    (s, c)
}

/// Checks a file as the candidate's passing check run's attestation.
fn checked(file: &str) -> Result<Claimed<'static>, String> {
    static SIGNERS: std::sync::LazyLock<Vec<Signer>> = std::sync::LazyLock::new(|| vec![signer()]);
    check(
        file.as_bytes(),
        &[key()],
        &repo(),
        PUSH,
        &run("success"),
        &SIGNERS,
    )
}

/// The honest attestation, with `change` made to its claims first: the
/// reason it's refused, if it is.
fn with_claims(change: impl FnOnce(&mut Value)) -> Result<Claimed<'static>, String> {
    let (s, mut c) = honest();
    change(&mut c);
    checked(&file(&s, &token(&c)))
}

#[test]
fn the_jobs_own_attestation_counts_and_is_kept_as_it_was_checked() {
    let (s, c) = honest();
    let t = token(&c);
    let claimed = checked(&file(&s, &t)).unwrap();
    assert_eq!(claimed.workflow_sha, SIGNER_SHA);
    assert!(!claimed.hosted);
    assert_eq!(
        claimed.attested.attest,
        Attest::GithubToken {
            statement: s,
            token: t
        }
    );
    assert_eq!(claimed.attested.result, Outcome::Pass);
    // GitHub gives a token's ids as strings, but a number is the same id.
    with_claims(|c| c["check_run_id"] = json!(RUN)).unwrap();
    // An audience is a string or a list of them; one holding just this is
    // this one.
    with_claims(|c| c["aud"] = json!([c["aud"].clone()])).unwrap();
    // GitHub's spelling of the signer's repo isn't the only one.
    with_claims(|c| {
        c["job_workflow_ref"] = json!("acme/CI/.github/workflows/gate.yml@refs/heads/main")
    })
    .unwrap();
    with_claims(|c| c["repository"] = json!("fieldmouseworks/remi")).unwrap();
    // Only GitHub's word that its own runner ran the job says it was hosted.
    assert!(
        with_claims(|c| c["runner_environment"] = json!("github-hosted"))
            .unwrap()
            .hosted
    );
    for other in [json!("self-hosted"), json!("GitHub-Hosted"), Value::Null] {
        assert!(
            !with_claims(|c| c["runner_environment"] = other)
                .unwrap()
                .hosted
        );
    }
}

#[test]
fn a_token_github_didnt_sign_doesnt_count() {
    let (s, c) = honest();
    let t = token(&c);
    // Its claims changed after it was signed.
    let (header, rest) = t.split_once('.').unwrap();
    let (_, signature) = rest.split_once('.').unwrap();
    let mut forged = c.clone();
    forged["sha"] = json!("d".repeat(40));
    let forged = format!(
        "{header}.{}.{signature}",
        URL_SAFE_NO_PAD.encode(forged.to_string())
    );
    let why = checked(&file(&s, &forged)).unwrap_err();
    assert!(why.contains("signature doesn't verify"), "{why}");
    // Signed by a key GitHub doesn't publish, or by one it names that isn't
    // an RSA key.
    for published in [
        Key {
            kid: "another".into(),
            ..key()
        },
        Key {
            kty: "EC".into(),
            ..key()
        },
    ] {
        let why = check(
            file(&s, &t).as_bytes(),
            &[published],
            &repo(),
            PUSH,
            &run("success"),
            &[signer()],
        )
        .unwrap_err();
        assert!(why.contains("isn't one GitHub publishes"), "{why}");
    }
    // Signed with anything but RS256, or not at all.
    for alg in ["HS256", "none", "RS512"] {
        let t = token_with(&json!({"alg": alg, "kid": KID}), &c);
        let why = checked(&file(&s, &t)).unwrap_err();
        assert!(why.contains(&format!("signed with {alg}")), "{why}");
    }
    // Not a JWT.
    for t in ["a.b", "a.b.c.d", "%%%.%%%.%%%"] {
        assert!(checked(&file(&s, t)).is_err(), "{t}");
    }
}

#[test]
fn a_token_counts_only_for_its_own_statement_run_and_commit() {
    let refused = |change: fn(&mut Value), says: &str| {
        let why = with_claims(change).unwrap_err();
        assert!(why.contains(says), "{says}: {why}");
    };
    refused(|c| c["iss"] = json!("https://token.example"), "issuer");
    // An audience for another statement, or with another beside it.
    refused(
        |c| c["aud"] = json!(format!("{AUDIENCE}{}", "0".repeat(64))),
        "audience",
    );
    refused(
        |c| c["aud"] = json!([c["aud"].clone(), "sts.amazonaws.com"]),
        "audience",
    );
    refused(|c| c["aud"] = Value::Null, "audience");
    refused(
        |c| c["repository"] = json!("FieldmouseWorks/burrow"),
        "FieldmouseWorks/burrow's",
    );
    // Asked for by any workflow but the one the machine names: the repo's
    // own, which a candidate can change, another shared CI, or one that
    // only starts like it. The
    // token's text is anyone's: one as long as the signer's name, shorter,
    // or with a character that crosses where it ends, is refused too.
    let signer = SIGNER.to_owned();
    for workflow in [
        "FieldmouseWorks/remi/.github/workflows/flake.yml@refs/heads/conary/train/x".into(),
        "FieldmouseWorks/burrow/.github/workflows/flake-check.yml@refs/heads/main".into(),
        "Acme/ci/.github/workflows/gate.yml.old@refs/heads/main".into(),
        "Acme/ci-fork/.github/workflows/gate.yml@refs/heads/main".into(),
        String::new(),
        signer.clone(),
        format!("{}x@", &signer[..signer.len() - 1]),
        format!("{signer}é@refs/heads/main"),
        format!("{}é", &signer[..signer.len() - 1]),
    ] {
        let why = with_claims(|c| c["job_workflow_ref"] = json!(workflow)).unwrap_err();
        assert!(why.contains("asked for by"), "{workflow}: {why}");
    }
    refused(|c| c["job_workflow_sha"] = json!("main"), "signer commit");
    refused(|c| c["check_run_id"] = json!("42"), "check run");
    refused(
        |c| {
            c.as_object_mut().unwrap().remove("check_run_id");
        },
        "check run",
    );
    refused(|c| c["sha"] = json!("d".repeat(40)), "its token is for");
}

#[test]
fn a_statement_counts_only_for_a_pass_on_the_candidates_tree_and_names_what_it_skipped() {
    // A statement that's changed, signed for as it is now: only what it
    // says decides.
    let says = |s: String, run: CheckRun| {
        let c = claims("FieldmouseWorks/remi", COMMIT, RUN, &s);
        check(
            file(&s, &token(&c)).as_bytes(),
            &[key()],
            &repo(),
            PUSH,
            &run,
            &[signer()],
        )
        .map(|claimed| claimed.attested)
    };
    let honest = statement(COMMIT, TREE, "pass");
    says(honest.clone(), run("success")).unwrap();
    let why = |s: String, run: CheckRun| says(s, run).unwrap_err();

    assert!(why(statement(&"d".repeat(40), TREE, "pass"), run("success")).contains("about"));
    assert!(why(statement(COMMIT, &"e".repeat(40), "pass"), run("success")).contains("tree"));
    // A failure attested is no pass, and a pass the check run doesn't
    // agree with doesn't count.
    assert!(why(statement(COMMIT, TREE, "fail"), run("success")).contains("says fail"));
    assert!(why(honest.clone(), run("failure")).contains("check run failure"));
    // One that skipped a check counts for those it ran, and says which it
    // skipped: what covers them is the counting policy's call.
    let skipped = honest.replace(r#""skipped":[]"#, r#""skipped":["agents"]"#);
    assert_ne!(skipped, honest);
    let claimed = says(skipped, run("success")).unwrap();
    assert_eq!(super::skipped(&claimed.attest).unwrap(), ["agents"]);
    let whole = says(honest.clone(), run("success")).unwrap();
    assert!(super::skipped(&whole.attest).unwrap().is_empty());
    let pr = honest.replace(
        r#""revision":null"#,
        r#""revision":{"base":"b","head":"h"}"#,
    );
    assert_ne!(pr, honest);
    assert!(why(pr, run("success")).contains("revision"));
    // A PR's subject, a predicate over more than one line, a line more.
    let revision = honest.replace("conary commit v1", "conary revision v1");
    assert!(why(revision, run("success")).contains("subject"));
    let pretty = format!(
        "conary commit v1\n{COMMIT}\n{}\n",
        serde_json::to_string_pretty(&json!({"result": "pass", "revision": null,
                                            "tree": TREE, "skipped": []}))
        .unwrap()
    );
    assert!(why(pretty, run("success")).contains("subject"));
    assert!(why(format!("{honest}more\n"), run("success")).contains("subject"));
}

#[test]
fn a_gate_that_broke_never_counts_as_a_pass() {
    let signed = |subject: &str, revision: &str| {
        format!(
            r#"{subject}{{"result":"error","revision":{revision},"tree":"{TREE}","skipped":[],"log":{{"sha256":"{}","artifact":"gate-log-1"}},"error":"couldn't write its log: No space left on device (os error 28)"}}
"#,
            "0".repeat(64)
        )
    };
    let push = signed(&format!("conary commit v1\n{COMMIT}\n"), "null");
    let revision = signed(
        &format!("conary revision v1\n{BASE}\n{COMMIT}\n"),
        &format!(r#"{{"base":"{BASE}","head":"{COMMIT}"}}"#),
    );
    let rev_subject = Subject::Revision {
        base: BASE,
        head: COMMIT,
        tree: TREE,
    };
    let signers = [signer()];
    for (broke, subject) in [(&push, PUSH), (&revision, rev_subject)] {
        let counted = |s: &str, conclusion: &str| {
            let c = claims("FieldmouseWorks/remi", COMMIT, RUN, s);
            check(
                file(s, &token(&c)).as_bytes(),
                &[key()],
                &repo(),
                subject,
                &run(conclusion),
                &signers,
            )
        };
        // Refused for what it says, whatever its check run concluded.
        for conclusion in ["success", "failure"] {
            let why = counted(broke, conclusion).unwrap_err();
            assert!(
                why.contains("says error"),
                "{subject:?} {conclusion}: {why}"
            );
        }
        // Nothing else in it is refused: saying pass, the same one counts.
        let passed = broke.replace(r#""result":"error""#, r#""result":"pass""#);
        let claimed = counted(&passed, "success").unwrap();
        assert_eq!(claimed.attested.result, Outcome::Pass);
    }
}

#[test]
fn a_revision_subject_binds_base_head_and_tree_and_reports_skipped() {
    let signers = [signer()];
    let subject = Subject::Revision {
        base: BASE,
        head: HEAD,
        tree: TREE,
    };
    let check_stmt = |s: &str| {
        let mut c = claims("FieldmouseWorks/remi", &"3".repeat(40), RUN, s);
        c["event_name"] = json!("pull_request");
        check(
            file(s, &token(&c)).as_bytes(),
            &[key()],
            &repo(),
            subject,
            &run("success"),
            &signers,
        )
    };
    let ok = revision_statement(BASE, HEAD, TREE, "pass");
    let claimed = check_stmt(&ok).unwrap();
    assert_eq!(claimed.attested.result, Outcome::Pass);
    assert!(super::skipped(&claimed.attested.attest).unwrap().is_empty());

    let with_skip = ok.replace(r#""skipped":[]"#, r#""skipped":["vm"]"#);
    let skipped_claimed = check_stmt(&with_skip).unwrap();
    assert_eq!(
        super::skipped(&skipped_claimed.attested.attest).unwrap(),
        ["vm"]
    );

    let other = "f".repeat(40);
    assert!(
        check_stmt(&revision_statement(&other, HEAD, TREE, "pass"))
            .unwrap_err()
            .contains("not")
    );
    assert!(
        check_stmt(&revision_statement(BASE, &other, TREE, "pass"))
            .unwrap_err()
            .contains("not")
    );
    assert!(
        check_stmt(&revision_statement(BASE, HEAD, &other, "pass"))
            .unwrap_err()
            .contains("tree")
    );
    // Older predicates carrying extra fields (such as `gate` or `checks`)
    // continue to parse cleanly.
    let legacy_extra = ok.replace(
        r#""skipped":[]"#,
        r#""skipped":[],"gate":{"workflow":"w"},"checks":[]"#,
    );
    assert_eq!(
        check_stmt(&legacy_extra).unwrap().attested.result,
        Outcome::Pass
    );
}

#[test]
fn a_file_is_its_statement_and_then_its_token() {
    let (s, c) = honest();
    let t = token(&c);
    // The token's line ends the file.
    assert!(checked(&format!("{s}{t}")).is_err());
    assert!(checked(&format!("{t}\n{s}")).is_err());
    assert!(checked("").is_err());
    assert!(
        check(
            &[0xff, b'\n', b'\n'],
            &[key()],
            &repo(),
            PUSH,
            &run("success"),
            &[signer()]
        )
        .is_err()
    );
    // As GitHub zips its artifact, and nothing else.
    let bytes = file(&s, &t).into_bytes();
    assert_eq!(unzip(&zipped(FILE, &bytes)).unwrap(), bytes);
    assert!(
        unzip(&zipped("flake.log", &bytes))
            .unwrap_err()
            .contains("no conary-attestation")
    );
    assert!(unzip(&bytes).unwrap_err().contains("not a zip"));
    let big = vec![b'a'; MOST as usize + 1];
    assert!(unzip(&zipped(FILE, &big)).unwrap_err().contains("past"));
}

const BASE: &str = "baba000000000000000000000000000000000000";
const HEAD: &str = "eded000000000000000000000000000000000000";
const PR: Subject = Subject::Negative {
    base: BASE,
    head: HEAD,
};

/// A negative run's statement, signed for as its job's token would be on a
/// PR (whose `sha` is GitHub's merge, not the head), checked as `run`'s.
fn negative_says(s: &str, run: &CheckRun) -> Result<Claimed<'static>, String> {
    static SIGNERS: std::sync::LazyLock<Vec<Signer>> = std::sync::LazyLock::new(|| vec![signer()]);
    let mut c = claims("FieldmouseWorks/remi", &"3".repeat(40), RUN, s);
    c["event_name"] = json!("pull_request");
    check(
        file(s, &token(&c)).as_bytes(),
        &[key()],
        &repo(),
        PR,
        run,
        &SIGNERS,
    )
}

#[test]
fn a_negative_counts_for_its_revision_with_what_its_tests_did_on_the_old_code() {
    // Caught, or nothing to catch: the check run's a success. Not caught:
    // it's red, and says the tests passed there.
    for (result, concluded, outcome) in [
        ("fail", "success", Outcome::Fail),
        ("none", "success", Outcome::None),
        ("pass", "failure", Outcome::Pass),
    ] {
        let s = negative_statement(BASE, HEAD, result);
        let claimed = negative_says(&s, &run(concluded)).unwrap();
        assert_eq!(claimed.attested.result, outcome, "{result}");
        assert!(matches!(
            claimed.attested.attest,
            Attest::GithubToken { ref statement, .. } if *statement == s
        ));
    }
    // A conclusion that doesn't agree with what it says.
    for (result, concluded) in [
        ("fail", "failure"),
        ("none", "failure"),
        ("pass", "success"),
    ] {
        let why =
            negative_says(&negative_statement(BASE, HEAD, result), &run(concluded)).unwrap_err();
        assert!(why.contains("check run"), "{result} {concluded}: {why}");
    }
    let why =
        negative_says(&negative_statement(BASE, HEAD, "fail"), &run("cancelled")).unwrap_err();
    assert!(why.contains("check run cancelled"), "{why}");
    // An error negative concludes failure, carries its one-line reason, and
    // is never mistaken for a passing negative.
    let err_stmt = format!(
        "conary negative v1\n{BASE}\n{HEAD}\n{}\n",
        json!({
            "result": "error",
            "revision": {"base": BASE, "head": HEAD},
            "tree": null,
            "tests": ["tests/new.rs"],
            "checks": ["crates"],
            "skipped": ["vm"],
            "log": {"sha256": "0".repeat(64), "artifact": "negative-log-1"},
            "error": "base check flaked",
        })
    );
    let claimed = negative_says(&err_stmt, &run("failure")).unwrap();
    assert_eq!(claimed.attested.result, Outcome::Error);
    assert_eq!(claimed.attested.error.as_deref(), Some("base check flaked"));
    assert!(negative_says(&err_stmt, &run("success")).is_err());
    // An error negative without a reason is refused.
    assert!(
        negative_says(&negative_statement(BASE, HEAD, "error"), &run("failure"))
            .unwrap_err()
            .contains("one line")
    );
}

#[test]
fn a_negative_counts_only_for_its_own_revision_and_never_as_a_push() {
    let honest = negative_statement(BASE, HEAD, "fail");
    let why = |s: String| negative_says(&s, &run("success")).unwrap_err();
    // Another head, or the same head on another base.
    let other = "f".repeat(40);
    assert!(why(negative_statement(BASE, &other, "fail")).contains("not"));
    assert!(why(negative_statement(&other, HEAD, "fail")).contains("not"));
    // The subject's lines and the predicate's revision have to agree.
    let moved = honest.replacen(
        &format!(r#""head":"{HEAD}""#),
        &format!(r#""head":"{other}""#),
        1,
    );
    assert_ne!(moved, honest);
    assert!(why(moved).contains("predicate is about"));
    // Some checks not built, or a result it doesn't know.
    let skipped =
        negative_statement(BASE, HEAD, "skipped").replace(r#""skipped":[]"#, r#""skipped":["vm"]"#);
    assert!(why(skipped).contains("skipped vm"));
    assert!(why(negative_statement(BASE, HEAD, "skipped")).contains("isn't a negative's"));
    assert!(why(negative_statement(BASE, HEAD, "maybe")).contains("isn't a negative's"));
    // A push's statement isn't a negative, nor is a negative a push's gate.
    assert!(why(statement(HEAD, TREE, "pass")).contains("negative run's subject"));
    let c = claims("FieldmouseWorks/remi", COMMIT, RUN, &honest);
    let as_push = check(
        file(&honest, &token(&c)).as_bytes(),
        &[key()],
        &repo(),
        PUSH,
        &run("success"),
        &[signer()],
    )
    .unwrap_err();
    assert!(as_push.contains("commit's subject"), "{as_push}");
    // The token's rules hold as they do for a push's.
    let mut c = claims("FieldmouseWorks/remi", COMMIT, 42, &honest);
    c["event_name"] = json!("pull_request");
    let wrong_run = check(
        file(&honest, &token(&c)).as_bytes(),
        &[key()],
        &repo(),
        PR,
        &run("success"),
        &[signer()],
    )
    .unwrap_err();
    assert!(wrong_run.contains("check run"), "{wrong_run}");

    // Astra Round-4 P1 #3: negative predicates must satisfy structural
    // invariants (`fail` requires tree, tests, checks, and empty `unrun`;
    // `none` requires null tree and empty lists).
    let bad_fail_cases = [
        json!({"result": "fail", "revision": {"base": BASE, "head": HEAD}, "tree": null, "tests": ["tests/new.rs"], "checks": ["crates"], "skipped": [], "unrun": [], "log": {"sha256": "0".repeat(64), "artifact": "l"}}),
        json!({"result": "fail", "revision": {"base": BASE, "head": HEAD}, "tree": "7".repeat(40), "tests": [], "checks": ["crates"], "skipped": [], "unrun": [], "log": {"sha256": "0".repeat(64), "artifact": "l"}}),
        json!({"result": "fail", "revision": {"base": BASE, "head": HEAD}, "tree": "7".repeat(40), "tests": ["tests/new.rs"], "checks": [], "skipped": [], "unrun": [], "log": {"sha256": "0".repeat(64), "artifact": "l"}}),
        json!({"result": "fail", "revision": {"base": BASE, "head": HEAD}, "tree": "7".repeat(40), "tests": ["tests/new.rs"], "checks": ["crates"], "skipped": [], "unrun": ["tests/new.rs"], "log": {"sha256": "0".repeat(64), "artifact": "l"}}),
        json!({"result": "fail", "revision": {"base": BASE, "head": HEAD}, "tree": null, "tests": [], "checks": [], "skipped": [], "unrun": ["tests/new.rs"], "log": {"sha256": "0".repeat(64), "artifact": "l"}}),
        json!({"result": "none", "revision": {"base": BASE, "head": HEAD}, "tree": "7".repeat(40), "tests": [], "checks": [], "skipped": [], "unrun": [], "log": {"sha256": "0".repeat(64), "artifact": "l"}}),
        json!({"result": "none", "revision": {"base": BASE, "head": HEAD}, "tree": null, "tests": ["tests/new.rs"], "checks": [], "skipped": [], "unrun": [], "log": {"sha256": "0".repeat(64), "artifact": "l"}}),
        // Astra Round-5 P1 #3: missing schema fields or extraneous `error` on `none`/`fail`.
        json!({"result": "none", "revision": {"base": BASE, "head": HEAD}, "skipped": [], "error": "could not plan"}),
        json!({"result": "none", "revision": {"base": BASE, "head": HEAD}, "tree": null, "tests": [], "checks": [], "skipped": [], "unrun": [], "error": "could not plan"}),
        json!({"result": "none", "revision": {"base": BASE, "head": HEAD}, "tests": [], "checks": [], "skipped": [], "unrun": []}),
        json!({"result": "none", "revision": {"base": BASE, "head": HEAD}, "tree": null, "tests": [], "checks": [], "skipped": []}),
        // Astra Round-6 P1 #4 & P2 #12: blank test/check names and explicit `"error": null`.
        json!({"result": "fail", "revision": {"base": BASE, "head": HEAD}, "tree": "7".repeat(40), "tests": [""], "checks": ["crates"], "skipped": [], "unrun": [], "log": {"sha256": "0".repeat(64), "artifact": "l"}}),
        json!({"result": "fail", "revision": {"base": BASE, "head": HEAD}, "tree": "7".repeat(40), "tests": ["tests/new.rs"], "checks": ["  "], "skipped": [], "unrun": [], "log": {"sha256": "0".repeat(64), "artifact": "l"}}),
        json!({"result": "none", "revision": {"base": BASE, "head": HEAD}, "tree": null, "tests": [], "checks": [], "skipped": [], "unrun": [], "error": null, "log": {"sha256": "0".repeat(64), "artifact": "l"}}),
    ];
    for pred in bad_fail_cases {
        let stmt = format!("conary negative v1\n{BASE}\n{HEAD}\n{pred}\n");
        assert!(
            negative_says(&stmt, &run("success")).is_err(),
            "malformed negative predicate must be refused: {pred}"
        );
    }
}

#[test]
fn a_signer_is_a_workflow_of_a_repo_and_counts_only_where_the_machine_names_it() {
    let named: Signer = SIGNER.parse().unwrap();
    assert_eq!(named.repo.to_string(), "Acme/ci");
    assert_eq!(named.workflow, ".github/workflows/gate.yml");
    assert_eq!(named.to_string(), SIGNER);
    for bad in [
        "",
        "Acme/ci",
        "Acme/ci/gate.yml",
        "Acme/ci/.github/workflows/",
        "Acme/ci/.github/workflows/sub/gate.yml",
        "Acme/ci/.github/workflows/gate.yml@refs/heads/main",
        "/ci/.github/workflows/gate.yml",
        "Acme//.github/workflows/gate.yml",
    ] {
        assert!(bad.parse::<Signer>().is_err(), "{bad:?}");
    }
    // The same job's token, by Acme's CI: it counts where the machine names
    // that workflow, and nowhere else, burrow's shared CI included.
    let (s, c) = honest();
    let f = file(&s, &token(&c));
    let under = |signer: &str| {
        check(
            f.as_bytes(),
            &[key()],
            &repo(),
            PUSH,
            &run("success"),
            &[signer.parse().unwrap()],
        )
        .map(|claimed| claimed.attested)
    };
    under(SIGNER).unwrap();
    for other in [
        "FieldmouseWorks/burrow/.github/workflows/flake-check.yml",
        "Acme/ci/.github/workflows/other.yml",
        "Acme/other/.github/workflows/gate.yml",
    ] {
        let why = under(other).unwrap_err();
        assert!(why.contains("asked for by"), "{other}: {why}");
    }
}

mod make;

#[test]
fn a_kept_attestation_stands_only_for_the_ci_run_it_was_checked_for() {
    let (s, c) = honest();
    let kept = Attest::GithubToken {
        statement: s,
        token: token(&c),
    };
    assert!(stands_for(&kept, &run("success")));
    // Another run, a URL and name shared or not: its token isn't that run's.
    let mut other = run("success");
    other.id = RUN + 1;
    assert!(!stands_for(&kept, &other));
    // A token naming no check run stands for none.
    let mut unnamed = c.clone();
    unnamed.as_object_mut().unwrap().remove("check_run_id");
    let unnamed = Attest::GithubToken {
        statement: String::new(),
        token: token(&unnamed),
    };
    assert!(!stands_for(&unnamed, &run("success")));
    // The run now carries a service statement: that counts in its place,
    // checked, and the token kept for it stands for nothing.
    let mut published = run("success");
    published.output = Some(crate::api::CheckOutput {
        text: Some(format!("{}\n", service::HEADER)),
    });
    assert!(!stands_for(&kept, &published));
    // A service attestation is checked from its run's output every time,
    // whatever the ledger kept of it.
    let service = Attest::Service {
        statement: format!("{}\n{{}}\n", service::HEADER),
        key: String::new(),
        signature: String::new(),
    };
    assert!(!stands_for(&service, &run("success")));
    assert!(!stands_for(&service, &published));
}

#[test]
fn a_ci_attestation_cannot_attest_a_check_the_machine_defines() {
    use crate::sim::Call;
    // Nothing on GitHub is asked: CI's statement names no recipe.
    let hub = crate::sim::Hub::new("FieldmouseWorks/remi", COMMIT);
    let trust = Trust {
        signers: vec![signer()],
        fresh: None,
        producers: service::Producers::default(),
    };
    let subject = Subject::Commit {
        commit: COMMIT,
        tree: TREE,
        definition: Some("d"),
    };
    let why = attested(&hub, &hub, &repo(), subject, &run("success"), &trust)
        .unwrap()
        .unwrap_err();
    assert!(
        why.contains("defines this check by d, which only a service's statement"),
        "{why}"
    );
    for call in [Call::Job, Call::Artifacts, Call::Artifact, Call::Keys] {
        assert_eq!(hub.count(call), 0, "{call:?}");
    }
}

#[test]
fn multi_signer_trust_checks_matched_signers_default_branch_and_fails_closed_when_empty() {
    use crate::sim::Call;
    let second_sha = "5252525252525252525252525252525252525252";
    let second_repo = "FieldmouseWorks/Conary";
    let second_ref = format!("{second_repo}/.github/workflows/cargo.yml");
    let second: Signer = second_ref.parse().unwrap();

    let s = statement(COMMIT, TREE, "pass");
    let hub2 = crate::sim::Hub::new("FieldmouseWorks/remi", COMMIT);
    hub2.add_repo(
        second_repo,
        "main",
        "5250000000000000000000000000000000000000",
    );
    hub2.set_signer_repo(second_repo, &[second_sha]);
    let run_id = hub2.check_run(COMMIT, "cargo", "success", None);
    let run2 = hub2
        .checks_on(COMMIT)
        .into_iter()
        .find(|r| r.id == run_id)
        .unwrap();
    let mut c2 = claims("FieldmouseWorks/remi", COMMIT, run_id, &s);
    c2["job_workflow_ref"] = json!(format!("{second_ref}@refs/heads/main"));
    c2["job_workflow_sha"] = json!(second_sha);
    c2["runner_environment"] = json!("github-hosted");
    hub2.attest(run_id, &file(&s, &token(&c2)));

    let both = Trust {
        signers: vec![signer(), second.clone()],
        fresh: None,
        producers: service::Producers::default(),
    };
    let ok = attested(&hub2, &hub2, &repo(), PUSH, &run2, &both)
        .unwrap()
        .unwrap();
    assert!(both.holds(&ok.attest));

    // Removing the matched signer stops kept attestations from holding.
    let first_only = Trust {
        signers: vec![signer()],
        ..both.clone()
    };
    assert!(!first_only.holds(&ok.attest));

    // A token claiming signer #2 with a commit that only exists on signer #1's
    // default branch MUST be rejected (matched-signer on_main binding).
    let hub_cross = crate::sim::Hub::new("FieldmouseWorks/remi", COMMIT);
    hub_cross.add_repo(
        second_repo,
        "main",
        "5250000000000000000000000000000000000000",
    );
    hub_cross.set_signer_repo(second_repo, &[second_sha]);
    let cross_id = hub_cross.check_run(COMMIT, "cargo", "success", None);
    let cross_run = hub_cross
        .checks_on(COMMIT)
        .into_iter()
        .find(|r| r.id == cross_id)
        .unwrap();
    let mut c_cross = claims("FieldmouseWorks/remi", COMMIT, cross_id, &s);
    c_cross["job_workflow_ref"] = json!(format!("{second_ref}@refs/heads/main"));
    c_cross["job_workflow_sha"] = json!(SIGNER_SHA);
    c_cross["runner_environment"] = json!("github-hosted");
    hub_cross.attest(cross_id, &file(&s, &token(&c_cross)));
    let why = attested(&hub_cross, &hub_cross, &repo(), PUSH, &cross_run, &both)
        .unwrap()
        .unwrap_err();
    assert!(
        why.contains(&format!("isn't on {second_repo}'s default branch")),
        "{why}"
    );

    // Empty signers fails closed with zero GitHub Actions API calls.
    let empty = Trust {
        signers: Vec::new(),
        fresh: None,
        producers: service::Producers::default(),
    };
    let hub_empty = crate::sim::Hub::new("FieldmouseWorks/remi", COMMIT);
    let why_empty = attested(&hub_empty, &hub_empty, &repo(), PUSH, &run2, &empty)
        .unwrap()
        .unwrap_err();
    assert!(
        why_empty.contains("no trusted signer workflows"),
        "{why_empty}"
    );
    for call in [Call::Job, Call::Artifacts, Call::Artifact, Call::Keys] {
        assert_eq!(hub_empty.count(call), 0, "{call:?}");
    }
}

#[test]
fn gate_error_respects_multiple_signers_and_empty_signers() {
    use crate::sim::Call;
    let second_sha = "5252525252525252525252525252525252525252";
    let second_repo = "FieldmouseWorks/Conary";
    let second_ref = format!("{second_repo}/.github/workflows/cargo.yml");
    let second: Signer = second_ref.parse().unwrap();
    let err_stmt = format!(
        "conary commit v1\n{COMMIT}\n{}\n",
        json!({
            "result": "error",
            "revision": null,
            "tree": TREE,
            "skipped": [],
            "log": {"sha256": "0".repeat(64), "artifact": "gate-log-1"},
            "error": "runner disk full",
        })
    );
    let hub = crate::sim::Hub::new("FieldmouseWorks/remi", COMMIT);
    hub.add_repo(
        second_repo,
        "main",
        "5250000000000000000000000000000000000000",
    );
    hub.set_signer_repo(second_repo, &[second_sha]);
    let id = hub.check_run(COMMIT, "cargo", "failure", None);
    let failed = hub
        .checks_on(COMMIT)
        .into_iter()
        .find(|r| r.id == id)
        .unwrap();
    let mut c = claims("FieldmouseWorks/remi", COMMIT, id, &err_stmt);
    c["job_workflow_ref"] = json!(format!("{second_ref}@refs/heads/main"));
    c["job_workflow_sha"] = json!(second_sha);
    c["runner_environment"] = json!("github-hosted");
    hub.attest(id, &file(&err_stmt, &token(&c)));

    let both = Trust {
        signers: vec![signer(), second],
        fresh: None,
        producers: service::Producers::default(),
    };
    assert_eq!(
        gate_error(&hub, &hub, &repo(), COMMIT, &failed, &both).unwrap(),
        Some("runner disk full".into())
    );

    // Cross-repo commit mismatch is rejected.
    let hub_cross = crate::sim::Hub::new("FieldmouseWorks/remi", COMMIT);
    hub_cross.add_repo(
        second_repo,
        "main",
        "5250000000000000000000000000000000000000",
    );
    hub_cross.set_signer_repo(second_repo, &[second_sha]);
    let id_c = hub_cross.check_run(COMMIT, "cargo", "failure", None);
    let failed_c = hub_cross
        .checks_on(COMMIT)
        .into_iter()
        .find(|r| r.id == id_c)
        .unwrap();
    let mut c_cross = claims("FieldmouseWorks/remi", COMMIT, id_c, &err_stmt);
    c_cross["job_workflow_ref"] = json!(format!("{second_ref}@refs/heads/main"));
    c_cross["job_workflow_sha"] = json!(SIGNER_SHA);
    c_cross["runner_environment"] = json!("github-hosted");
    hub_cross.attest(id_c, &file(&err_stmt, &token(&c_cross)));
    assert_eq!(
        gate_error(&hub_cross, &hub_cross, &repo(), COMMIT, &failed_c, &both).unwrap(),
        None
    );

    // Empty signers returns Ok(None) with zero API calls.
    let empty = Trust {
        signers: Vec::new(),
        fresh: None,
        producers: service::Producers::default(),
    };
    let hub_empty = crate::sim::Hub::new("FieldmouseWorks/remi", COMMIT);
    assert_eq!(
        gate_error(&hub_empty, &hub_empty, &repo(), COMMIT, &failed, &empty).unwrap(),
        None
    );
    for call in [Call::Job, Call::Artifacts, Call::Artifact, Call::Keys] {
        assert_eq!(hub_empty.count(call), 0, "{call:?}");
    }
}
