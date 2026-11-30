//! `cn flow pause` and `cn flow resume` write and lift a repository's pause
//! in the flow's data directory alone: no daemon, GitHub, token,
//! configuration or deploy, and not kept off by a pass that holds the
//! repository's lock.
use std::process::{Command, Output};

#[allow(dead_code)]
#[path = "support/github.rs"]
mod hub;

fn cn(data: &std::path::Path, args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_cn"))
        .arg("flow")
        .args(args)
        .arg("--data")
        .arg(data)
        .env_clear()
        .env("GITHUB_API_URL", "http://127.0.0.1:1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn pause_and_resume_need_nothing_but_the_data_directory() {
    let data = tempfile::tempdir().unwrap();
    let dir = data.path().join("flow/owner/repo");
    std::fs::create_dir_all(&dir).unwrap();
    // A pass in progress holds the repository's lock throughout.
    let lock = std::fs::File::create(dir.join("lock")).unwrap();
    lock.try_lock().unwrap();

    let printed = cn(
        data.path(),
        &["pause", "Owner/Repo", "--reason", "moving the machine"],
    );
    let printed: serde_json::Value = serde_json::from_slice(&printed.stdout).unwrap();
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("pause")).unwrap()).unwrap();
    assert_eq!(printed, saved);
    assert_eq!(saved["scope"], "repository");
    assert_eq!(saved["reason"], "moving the machine");

    cn(data.path(), &["resume", "Owner/Repo"]);
    assert!(!dir.join("pause").exists());
    // Resuming what isn't paused is allowed too.
    cn(data.path(), &["resume", "Owner/Repo"]);
}

/// `--all` (or a quoted `'*'`) is the machine: its pause is written beside
/// the repositories' with nothing but the data directory, `cn flow status
/// --all` shows it, and resuming it leaves a repository's own pause.
#[test]
fn the_machines_pause_needs_nothing_but_the_data_directory() {
    let data = tempfile::tempdir().unwrap();
    let machine = data.path().join("flow/machine.pause");
    cn(data.path(), &["pause", "Owner/Repo", "--reason", "its own"]);
    for all in [&["--all"][..], &["*"]] {
        let printed = cn(
            data.path(),
            &[&["pause"], all, &["--reason", "moving the machine"]].concat(),
        );
        let printed: serde_json::Value = serde_json::from_slice(&printed.stdout).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&machine).unwrap()).unwrap();
        assert_eq!(printed, saved);
        assert_eq!(saved["scope"], "machine");

        let status = cn(data.path(), &[&["status"], all].concat());
        let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(status["pause"], saved);

        cn(data.path(), &[&["resume"], all].concat());
        assert!(!machine.exists());
        let status = cn(data.path(), &[&["status"], all].concat());
        let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(status["pause"], serde_json::Value::Null);
    }
    assert!(data.path().join("flow/owner/repo/pause").exists());
}

/// `cn` run with the flow's data directory, GitHub unreachable, and failing.
fn refused(data: &std::path::Path, args: &[&str]) -> String {
    let ledger = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cn"))
        .arg("--ledger")
        .arg(ledger.path())
        .args(args)
        .arg("--data")
        .arg(data)
        .args(["--anchor-repo", "o/anchor"])
        .env_clear()
        .env("GITHUB_API_URL", "http://127.0.0.1:1")
        .env("GH_TOKEN", "token")
        .output()
        .unwrap();
    assert!(!output.status.success());
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The commands that act beside the flow, a train's drop and an undo, are
/// refused while the machine or their repository is paused, before they
/// ask GitHub anything; and refused when a pause doesn't read.
#[test]
fn a_drop_and_an_undo_are_refused_while_paused() {
    let data = tempfile::tempdir().unwrap();
    let candidate = conary_core::CandidateId::new().unwrap().to_string();
    let drop = |repo: &'static str| ["train", "drop", repo, candidate.as_str()].map(String::from);
    let undo = |repo: &'static str| ["undo", "--reason", "red", repo].map(String::from);
    let paused = |args: &[String]| {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        refused(data.path(), &args).contains("paused")
    };

    // Unpaused, each gets as far as the ledger, which isn't there.
    assert!(!paused(&drop("o/r")));
    assert!(!paused(&undo("o/r#3")));

    cn(data.path(), &["pause", "o/r", "--reason", "its own"]);
    assert!(paused(&drop("o/r")));
    assert!(paused(&undo("o/r#3")));
    assert!(paused(
        &["undo", "--reason", "red", "--since", "0", "--repo", "o/r"].map(String::from)
    ));
    assert!(!paused(&drop("o/other")));
    assert!(!paused(&undo("o/other#3")));

    cn(
        data.path(),
        &["pause", "--all", "--reason", "moving the machine"],
    );
    assert!(paused(&drop("o/other")));
    assert!(paused(&undo("o/other#3")));
    assert!(paused(
        &["undo", "--reason", "red", "--actor", "s"].map(String::from)
    ));

    std::fs::write(data.path().join("flow/machine.pause"), b"{").unwrap();
    let unreadable = refused(data.path(), &["train", "drop", "o/other", &candidate]);
    assert!(!unreadable.contains("ledger"), "{unreadable}");
}

/// `cn undo --actor` checks the repositories that hold the session's changes
/// once the ledger is open and refuses when any of them is paused, without
/// touching GitHub for that repository.
#[test]
fn an_actor_undo_is_refused_when_its_repo_is_paused() {
    use conary_core::op::{Actor, ActorKind, Body, Repo};
    use conary_core::{ChangeId, log};
    use conary_github::{Api, Tokens, anchor};

    let url = hub::github(&[("o/r", hub::Pulls::Unavailable)]);
    let ledger = hub::ledger(&url);
    let key = log::load_signing_key(&log::key_path(ledger.path())).unwrap();
    let api = Api::new(&url, Tokens::given("a token"));
    let mut anchored = anchor::open(ledger.path(), key, &api, hub::ANCHOR).unwrap();
    anchored
        .store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: "o/r".parse::<Repo>().unwrap(),
            pr: 3,
            author: Actor {
                kind: ActorKind::Agent,
                login: "agent".into(),
                session: Some("s".into()),
            },
        })
        .unwrap();
    anchored.publish(&api).unwrap();
    drop(anchored);

    let data = tempfile::tempdir().unwrap();
    cn(data.path(), &["pause", "o/r", "--reason", "its own"]);
    let data_arg = data.path().to_str().unwrap();

    let paused = hub::cn(
        ledger.path(),
        &url,
        &[
            "undo", "--reason", "red", "--actor", "s", "--data", data_arg,
        ],
    );
    assert!(!paused.status.success());
    let stderr = String::from_utf8_lossy(&paused.stderr);
    assert!(
        stderr.contains("the machine or the repository was paused before this effect"),
        "{stderr}"
    );

    cn(data.path(), &["resume", "o/r"]);
    let unpaused = hub::cn(
        ledger.path(),
        &url,
        &[
            "undo", "--reason", "red", "--actor", "s", "--data", data_arg,
        ],
    );
    assert!(!unpaused.status.success());
    let stderr = String::from_utf8_lossy(&unpaused.stderr);
    assert!(!stderr.contains("paused"), "{stderr}");
}
