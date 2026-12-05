//! `cn flow db` and `cn flow export-legacy`: conaryd's `flow.db` looked
//! into and repaired by hand, each change audited with its `--why`, a
//! refusal exiting 65 with nothing done, and the mailbox handed back, every
//! field, for a conaryd from before it.
use std::path::Path;
use std::process::{Command, Output};

use conary_github::events::store::LegacyMailbox;
use conary_github::events::{Kick, Queue};
use serde_json::Value;

fn cn(data: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cn"))
        .arg("flow")
        .args(args)
        .arg("--data")
        .arg(data)
        .env_clear()
        .env("USER", "operator")
        .output()
        .unwrap()
}

/// `cn flow ARGS --data DATA`, which must succeed: its `result`.
fn ok(data: &Path, args: &[&str]) -> Value {
    let out = cn(data, args);
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        printed["flow_db"],
        data.join("flow.db").display().to_string()
    );
    printed["result"].clone()
}

/// `cn flow ARGS --data DATA`, which must be refused: its stderr.
fn refused(data: &Path, args: &[&str]) -> String {
    let out = cn(data, args);
    assert_eq!(out.status.code(), Some(65), "{args:?}: {out:?}");
    String::from_utf8(out.stderr).unwrap()
}

/// A data directory whose mailbox has `o/r` recovering after a failed pass
/// that met GitHub's rate limit, and `o/s` pending.
fn data() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    for repo in ["o/r", "o/s"] {
        queue
            .kick(Kick {
                repo: repo.into(),
                pr: None,
            })
            .unwrap();
    }
    let work = queue.take(100).unwrap().unwrap();
    assert_eq!(work.repo, "o/r");
    queue.fail(&work, 100, Some(600)).unwrap();
    dir
}

#[test]
fn status_and_mailbox_show_read_the_whole_database() {
    let dir = data();
    let status = ok(dir.path(), &["db", "status"]);
    assert_eq!(status["user_version"], 1);
    assert_eq!(status["counts"]["pending"], 1);
    assert_eq!(status["counts"]["recovery"], 1);
    assert_eq!(status["limited"], 700);
    assert!(status["db_bytes"].as_u64().unwrap() > 0);
    let shown = ok(dir.path(), &["db", "mailbox", "show", "--repo", "O/R"]);
    assert_eq!(shown["recovery"]["o/r"]["at"], 700);
    assert_eq!(shown["pending"], serde_json::json!([]), "o/s is another's");
    let all = ok(dir.path(), &["db", "mailbox", "show"]);
    assert_eq!(all["pending"], serde_json::json!(["o/s"]));
}

#[test]
fn every_repair_needs_a_why_and_is_audited() {
    let dir = data();
    let data = dir.path();
    let out = cn(data, &["db", "mailbox", "clear-limit"]);
    assert_eq!(out.status.code(), Some(2), "clap refuses no --why: {out:?}");
    let err = refused(data, &["db", "mailbox", "clear-limit", "--why", " "]);
    assert!(err.contains("--why"), "{err}");

    let cleared = ok(
        data,
        &["db", "mailbox", "clear-limit", "--why", "reset early"],
    );
    assert_eq!(cleared["cleared_until"], 700);
    let err = refused(data, &["db", "mailbox", "clear-limit", "--why", "again"]);
    assert!(err.contains("holds no repository"), "{err}");
    let cleared = ok(
        data,
        &["db", "mailbox", "clear-recovery", "o/r", "--why", "fixed"],
    );
    assert_eq!(cleared["cleared"]["attempts"], 1);
    ok(data, &["db", "deliveries", "prune", "--why", "tidy"]);
    ok(data, &["db", "deliveries", "clear", "--why", "start over"]);
    let checkpoint = ok(data, &["db", "checkpoint", "--why", "backup"]);
    assert_eq!(checkpoint["busy"], false);
    let audit = ok(data, &["db", "audit", "--limit", "10"]);
    let actions: Vec<&str> = audit
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        actions,
        [
            "checkpoint",
            "clear-deliveries",
            "prune-deliveries",
            "clear-recovery",
            "clear-limit"
        ]
    );
    assert_eq!(audit[4]["why"], "reset early");
    assert!(
        audit[4]["actor"]
            .as_str()
            .unwrap()
            .starts_with("operator (uid "),
        "{audit}"
    );
}

#[test]
fn unstick_running_and_export_wait_for_the_worker_to_stop() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let queue = Queue::open(data).unwrap();
    queue
        .kick(Kick {
            repo: "o/r".into(),
            pr: None,
        })
        .unwrap();
    queue.take(1).unwrap().unwrap();
    let why = ["--why", "hung"];
    let unstick = [&["db", "mailbox", "unstick-running", "o/r"][..], &why].concat();
    assert!(refused(data, &unstick).contains("stop it first"));
    assert!(refused(data, &["export-legacy"]).contains("stop it first"));
    assert!(!data.join("events.json").exists());
    drop(queue);
    ok(data, &unstick);

    let exported = ok(data, &["export-legacy"]);
    assert_eq!(exported["delivery_count"], 0);
    let mailbox: LegacyMailbox =
        serde_json::from_slice(&std::fs::read(data.join("events.json")).unwrap()).unwrap();
    assert_eq!(mailbox.pending.into_iter().collect::<Vec<_>>(), ["o/r"]);
    assert!(data.join("deliveries.json").exists());
    assert!(refused(data, &["export-legacy"]).contains("--force"));
    ok(data, &["export-legacy", "--force"]);
}

#[test]
fn a_directory_with_no_database_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let err = refused(dir.path(), &["db", "status"]);
    assert!(err.contains("no flow.db"), "{err}");
    assert!(!dir.path().join("flow.db").exists());
}

#[test]
fn human_output_is_indented_unless_json_is_asked() {
    let dir = data();
    let run = |extra: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_cn"))
            .args(extra)
            .args(["flow", "db", "status", "--data"])
            .arg(dir.path())
            .env_clear()
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(run(&[]).lines().count(), 1);
    assert!(run(&["--human"]).lines().count() > 1);
    let both = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["--human", "flow", "db", "--json", "status", "--data"])
        .arg(dir.path())
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(both.stdout).unwrap().lines().count(), 1);
}
