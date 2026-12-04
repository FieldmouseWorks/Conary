//! `cn`'s cache, `cache.db`: where it's kept (`--cache-dir`,
//! `CONARY_CACHE_DIR`, or beside its reader), and `cn cache`, which looks
//! into it and changes it by hand, each change audited.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

#[allow(dead_code)]
#[path = "support/github.rs"]
mod hub;
use hub::{Pulls, ledger};

const SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";

/// `cn` with the ledger in `ledger`, GitHub at `url`, and `env` besides.
fn cn(ledger: &Path, url: &str, env: &[(&str, &Path)], args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cn"));
    cmd.args(args)
        .env_clear()
        .env("CONARY_LEDGER", ledger)
        .env("GITHUB_API_URL", url)
        .env("CONARY_ANCHOR_REPO", hub::ANCHOR)
        .env("CONARY_REVIEWERS", "fieldmouse-steward:1")
        .env("CONARY_OWN_CONTEXTS", "review-settled")
        .env("GH_TOKEN", "a token")
        .env("USER", "tester");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

/// What `cn` printed, its one JSON line read.
fn json(out: &Output) -> Value {
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn tagged(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("CACHEDIR.TAG"))
        .is_ok_and(|t| t.lines().next() == Some(SIGNATURE))
}

/// Unset, the writer's cache is `cache` in the ledger's directory; given,
/// by `CONARY_CACHE_DIR` or `--cache-dir`, it's there and nowhere else,
/// tagged as a cache, and a later sync reads on condition from it.
#[test]
fn the_cache_is_where_it_is_given_or_beside_the_ledger() {
    let (url, state) = hub::github_with(&[("o/r", Pulls::Empty)]);
    let dir = ledger(&url);
    let ledger_dir = dir.path();
    let out = cn(ledger_dir, &url, &[], &["sync", "o/r"]);
    assert!(out.status.success(), "{out:?}");
    let beside = ledger_dir.join("cache");
    assert!(beside.join("cache.db").is_file());
    assert!(tagged(&beside));
    assert!(!tagged(ledger_dir), "the ledger itself is tagged");

    let place = tempfile::tempdir().unwrap();
    let elsewhere = place.path().join("cache");
    std::fs::remove_dir_all(&beside).unwrap();
    let before = state.lock().unwrap().conditional;
    for _ in 0..2 {
        let out = cn(
            ledger_dir,
            &url,
            &[("CONARY_CACHE_DIR", &elsewhere)],
            &["sync", "o/r"],
        );
        assert!(out.status.success(), "{out:?}");
    }
    assert!(elsewhere.join("cache.db").is_file());
    assert!(tagged(&elsewhere));
    assert!(!beside.exists(), "kept beside the ledger as well");
    assert!(
        state.lock().unwrap().conditional > before,
        "nothing asked on condition from the cache given"
    );

    // The flag says the same, and `cn cache` opens the one given.
    let stats = json(&cn(
        ledger_dir,
        &url,
        &[],
        &["cache", "--cache-dir", elsewhere.to_str().unwrap(), "stats"],
    ));
    assert_eq!(
        stats["cache"],
        elsewhere.join("cache.db").display().to_string()
    );
    assert!(stats["result"]["etags"]["ledger"].as_u64().unwrap() > 0);
    assert!(!beside.exists());

    // `--data` names the flow's; one that isn't there is refused, and not
    // made, so a mistyped directory stays as it was.
    let data = place.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let missing = cn(
        ledger_dir,
        &url,
        &[],
        &["cache", "--data", data.to_str().unwrap(), "stats"],
    );
    assert_eq!(missing.status.code(), Some(65), "{missing:?}");
    let said = String::from_utf8_lossy(&missing.stderr);
    assert!(
        said.contains(&data.join("cache").display().to_string()),
        "{said}"
    );
    assert!(!data.join("cache").exists());
    let typo = place.path().join("typo");
    let missing = cn(
        ledger_dir,
        &url,
        &[],
        &["cache", "--cache-dir", typo.to_str().unwrap(), "stats"],
    );
    assert_eq!(missing.status.code(), Some(65), "{missing:?}");
    assert!(!typo.exists());
}

/// `cn cache`: stats, list and get read; delete, prune and clear change,
/// each with a reason, each audited, and the audit is listed. The merge
/// bases' file that came before is moved in by the first sync.
#[test]
fn cn_cache_looks_and_changes_by_hand_with_an_audit() {
    let (url, _) = hub::github_with(&[("o/r", Pulls::Empty)]);
    let dir = ledger(&url);
    let ledger_dir = dir.path();
    let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    std::fs::write(
        ledger_dir.join("merge-bases"),
        format!("FieldmouseWorks/burrow {a} {b} {c}\n"),
    )
    .unwrap();
    let out = cn(ledger_dir, &url, &[], &["sync", "o/r"]);
    assert!(out.status.success(), "{out:?}");
    assert!(!ledger_dir.join("merge-bases").exists());
    let run = |args: &[&str]| cn(ledger_dir, &url, &[], &[&["cache"], args].concat());

    let stats = json(&run(&["stats"]))["result"].clone();
    assert_eq!(stats["schema"], 1);
    assert_eq!(stats["merge_bases"], 1);
    assert_eq!(stats["audit"], 0);
    let kept = stats["etags"]["entries"].as_u64().unwrap();
    assert!(kept > 0, "{stats}");

    let listed = json(&run(&["list", "etags", "--scope", "ledger"]))["result"].clone();
    let url0 = listed["etags"][0]["url"].as_str().unwrap().to_owned();
    assert!(listed["etags"][0].get("body").is_none());
    let got = json(&run(&["get", "etag", "ledger", &url0, "--body"]))["result"].clone();
    assert_eq!(got["url"], url0);
    assert!(got["body"].is_string());
    // Merge bases are asked for in any spelling of the repository.
    let base = json(&run(&[
        "get",
        "merge-base",
        "fieldmouseworks/BURROW",
        &a,
        &b,
    ]))["result"]
        .clone();
    assert_eq!(base["merge_base"], c);

    // A change needs a reason: without one, nothing is done.
    let none = run(&["delete", "etag", "ledger", &url0]);
    assert_eq!(none.status.code(), Some(65), "{none:?}");
    let blank = run(&["delete", "etag", "ledger", &url0, "--reason", " "]);
    assert_eq!(blank.status.code(), Some(65), "{blank:?}");
    assert_eq!(json(&run(&["audit"]))["result"], Value::Array(vec![]));

    let deleted = json(&run(&[
        "delete",
        "etag",
        "ledger",
        &url0,
        "--reason",
        "stale entry",
    ]));
    assert_eq!(deleted["result"]["deleted"], 1);
    let gone = run(&["get", "etag", "ledger", &url0]);
    assert_eq!(gone.status.code(), Some(65), "{gone:?}");
    let deleted = json(&run(&[
        "delete",
        "merge-base",
        "FieldmouseWorks/burrow",
        &a,
        &b,
        "--reason",
        "wrong base",
    ]));
    assert_eq!(deleted["result"]["deleted"], 1);
    let pruned = json(&run(&["prune", "--reason", "by hand"]))["result"].clone();
    assert_eq!(
        (pruned["expired"].clone(), pruned["evicted"].clone()),
        (0.into(), 0.into())
    );
    let cleared = json(&run(&["clear", "etags", "--reason", "start over"]))["result"].clone();
    assert_eq!(cleared["etags"], kept - 1);
    assert_eq!(cleared["merge_bases"], 0);

    let audit = json(&run(&["audit"]))["result"].clone();
    let rows: Vec<(String, String)> = audit
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["action"].as_str().unwrap().into(),
                r["reason"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("clear".into(), "start over".into()),
            ("prune".into(), "by hand".into()),
            ("delete".into(), "wrong base".into()),
            ("delete".into(), "stale entry".into()),
        ]
    );
    let actor = audit[0]["actor"].as_str().unwrap();
    assert!(actor.starts_with("tester (uid "), "{actor}");
    let stats = json(&run(&["stats"]))["result"].clone();
    assert_eq!(
        (stats["etags"]["entries"].clone(), stats["audit"].clone()),
        (0.into(), 4.into())
    );
}
