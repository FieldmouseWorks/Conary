//! `cn flow pause` and `cn flow resume` write and lift a repository's pause
//! in the flow's data directory alone: no daemon, GitHub, token,
//! configuration or deploy, and not kept off by a pass that holds the
//! repository's lock.
use std::process::{Command, Output};

use crate::hub;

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
                id: None,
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

fn write_events_config(path: &std::path::Path, data: &std::path::Path) {
    let config = serde_json::json!({
        "listen": "127.0.0.1:8090",
        "secret_path": "/etc/conary/webhook-secret",
        "repos": ["o/r"],
        "data": data,
        "flow_config": "/etc/conary/flow.json",
        "policy": "/etc/conary/policy.json",
        "token_command": "true",
        "anchor_repo": "o/ledger",
        "worker": "/usr/bin/cn"
    });
    std::fs::write(path, config.to_string()).unwrap();
}

#[test]
fn pause_resume_status_resolve_events_config_and_require_target_data_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let xdg_state = tmp.path().join("xdg-state");
    std::fs::create_dir_all(&xdg_state).unwrap();

    // Without --data, --events-config, or --ledger, pause/resume/status fail closed
    // and never touch the implicit default ledger data directory.
    let missing = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["flow", "pause", "--all", "--reason", "maintenance"])
        .env_clear()
        .env("XDG_STATE_HOME", &xdg_state)
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(
        !xdg_state.join("conary/data/flow/machine.pause").exists(),
        "default state path should stay untouched"
    );

    // --events-config and CONARY_EVENTS_CONFIG target runtime.data.
    let data = tmp.path().join("conaryd-data");
    let events_cfg = tmp.path().join("events.json");
    write_events_config(&events_cfg, &data);

    let paused = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["flow", "pause", "--all", "--events-config"])
        .arg(&events_cfg)
        .args(["--reason", "maintenance"])
        .env_clear()
        .output()
        .unwrap();
    assert!(
        paused.status.success(),
        "{}",
        String::from_utf8_lossy(&paused.stderr)
    );
    let machine_pause = data.join("flow/machine.pause");
    assert!(machine_pause.exists());

    let status = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["flow", "status", "--all"])
        .env_clear()
        .env("CONARY_EVENTS_CONFIG", &events_cfg)
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["pause"]["scope"], "machine");
    assert_eq!(status["pause"]["reason"], "maintenance");

    let resumed = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["flow", "resume", "--all"])
        .env_clear()
        .env("CONARY_EVENTS_CONFIG", &events_cfg)
        .output()
        .unwrap();
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert!(!machine_pause.exists());

    // --data / CONARY_DATA takes precedence even when CONARY_EVENTS_CONFIG is broken.
    let override_data = tmp.path().join("override-data");
    let overridden = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["flow", "pause", "--all", "--data"])
        .arg(&override_data)
        .args(["--reason", "override"])
        .env_clear()
        .env("CONARY_EVENTS_CONFIG", tmp.path().join("missing.json"))
        .output()
        .unwrap();
    assert!(
        overridden.status.success(),
        "{}",
        String::from_utf8_lossy(&overridden.stderr)
    );
    assert!(override_data.join("flow/machine.pause").exists());
    assert!(!machine_pause.exists());

    // Unreadable/invalid --events-config fails closed when --data is absent.
    let bad_cfg = tmp.path().join("bad-events.json");
    std::fs::write(&bad_cfg, b"{").unwrap();
    let failed = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["flow", "pause", "--all", "--events-config"])
        .arg(&bad_cfg)
        .args(["--reason", "bad"])
        .env_clear()
        .output()
        .unwrap();
    assert!(!failed.status.success());

    // CONARY_LEDGER alone never substitutes for --data / --events-config on
    // pause-sensitive commands, and leaves <ledger>/data untouched.
    let ledger = tmp.path().join("ledger");
    std::fs::create_dir_all(&ledger).unwrap();
    let flow_cfg = tmp.path().join("flow.json");
    let policy_cfg = tmp.path().join("policy.json");
    std::fs::write(&flow_cfg, "{}").unwrap();
    std::fs::write(&policy_cfg, "{}").unwrap();
    let candidate = conary_core::CandidateId::new().unwrap().to_string();
    for args in [
        vec!["flow", "pause", "--all", "--reason", "via-ledger"],
        vec!["flow", "resume", "--all"],
        vec!["flow", "status", "--all"],
        vec![
            "flow",
            "pass",
            "o/r",
            "--config",
            flow_cfg.to_str().unwrap(),
            "--policy",
            policy_cfg.to_str().unwrap(),
        ],
        vec![
            "flow",
            "kick",
            "o/r",
            "--config",
            flow_cfg.to_str().unwrap(),
            "--policy",
            policy_cfg.to_str().unwrap(),
        ],
        vec![
            "undo",
            "--reason",
            "red",
            "--anchor-repo",
            "o/anchor",
            "o/r#3",
        ],
        vec![
            "train",
            "drop",
            "--anchor-repo",
            "o/anchor",
            "o/r",
            candidate.as_str(),
        ],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_cn"))
            .args(&args)
            .env_clear()
            .env("CONARY_LEDGER", &ledger)
            .env("GH_TOKEN", "token")
            .env("GITHUB_API_URL", "http://127.0.0.1:1")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("CONARY_DATA"), "{args:?}: {stderr}");
    }
    assert!(!ledger.join("data/flow/machine.pause").exists());
}

#[test]
fn undo_and_train_drop_honor_conary_events_config_for_pauses() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("conaryd-data");
    let events_cfg = tmp.path().join("events.json");
    let ledger = tmp.path().join("ledger");
    std::fs::create_dir_all(&ledger).unwrap();
    write_events_config(&events_cfg, &data);

    let pause_out = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["flow", "pause", "o/r", "--reason", "events pause"])
        .env_clear()
        .env("CONARY_EVENTS_CONFIG", &events_cfg)
        .output()
        .unwrap();
    assert!(
        pause_out.status.success(),
        "{}",
        String::from_utf8_lossy(&pause_out.stderr)
    );

    let flow_cfg = tmp.path().join("flow.json");
    let policy_cfg = tmp.path().join("policy.json");
    std::fs::write(&flow_cfg, "{}").unwrap();
    std::fs::write(&policy_cfg, "{}").unwrap();
    let candidate = conary_core::CandidateId::new().unwrap().to_string();
    for args in [
        vec!["undo", "--reason", "red", "o/r#3"],
        vec!["train", "drop", "o/r", candidate.as_str()],
        vec![
            "flow",
            "pass",
            "o/r",
            "--config",
            flow_cfg.to_str().unwrap(),
            "--policy",
            policy_cfg.to_str().unwrap(),
        ],
        vec![
            "flow",
            "kick",
            "o/r",
            "--config",
            flow_cfg.to_str().unwrap(),
            "--policy",
            policy_cfg.to_str().unwrap(),
        ],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_cn"))
            .arg("--ledger")
            .arg(&ledger)
            .args(&args)
            .args(["--anchor-repo", "o/anchor"])
            .env_clear()
            .env("CONARY_EVENTS_CONFIG", &events_cfg)
            .env("GITHUB_API_URL", "http://127.0.0.1:1")
            .env("GH_TOKEN", "token")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("CONARY_DATA"),
            "{args:?} should resolve CONARY_EVENTS_CONFIG: {stderr}"
        );
        if matches!(args[0], "undo" | "train") {
            assert!(stderr.contains("paused"), "{args:?}: {stderr}");
        }
    }
}

#[test]
fn flow_kick_enqueues_and_nudges_when_conaryd_holds_mailbox_and_ledger() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let ledger = tmp.path().join("ledger");
    let events_cfg = tmp.path().join("events.json");
    write_events_config(&events_cfg, &data);
    std::fs::create_dir_all(&ledger).unwrap();
    let _ledger_lock = conary_core::log::Lock::take(&ledger).unwrap();
    let queue = conary_github::events::Queue::open(&data).unwrap();
    queue.set_events_config(&events_cfg).unwrap();

    let flow_cfg = tmp.path().join("flow.json");
    let policy_cfg = tmp.path().join("policy.json");
    std::fs::write(&flow_cfg, "{}").unwrap();
    std::fs::write(&policy_cfg, "{}").unwrap();

    // Even if CONARY_EVENTS_CONFIG points to a missing file, `--data` must
    // ignore it and resolve conaryd's repos from the target data directory.
    let out = Command::new(env!("CARGO_BIN_EXE_cn"))
        .arg("--ledger")
        .arg(&ledger)
        .args([
            "flow",
            "kick",
            "O/R",
            "--data",
            data.to_str().unwrap(),
            "--config",
            flow_cfg.to_str().unwrap(),
            "--policy",
            policy_cfg.to_str().unwrap(),
            "--anchor-repo",
            "o/anchor",
        ])
        .env_clear()
        .env("CONARY_EVENTS_CONFIG", tmp.path().join("nonexistent.json"))
        .env("GITHUB_API_URL", "http://127.0.0.1:1")
        .env("GH_TOKEN", "token")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "cn flow kick should delegate to running conaryd instead of taking ledger lock: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        data.join("flow/mailbox.nudge").exists(),
        "cn flow kick should touch mailbox.nudge"
    );
    let work = queue
        .take(100)
        .unwrap()
        .expect("kick should enqueue repo in flow.db");
    assert_eq!(work.repo, "o/r");
}

#[test]
fn flow_kick_follows_live_events_config_edits_without_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let events_cfg = tmp.path().join("events.json");
    write_events_config(&events_cfg, &data);
    let queue = conary_github::events::Queue::open(&data).unwrap();
    queue.set_events_config(&events_cfg).unwrap();

    let flow_cfg = tmp.path().join("flow.json");
    let policy_cfg = tmp.path().join("policy.json");
    std::fs::write(&flow_cfg, "{}").unwrap();
    std::fs::write(&policy_cfg, "{}").unwrap();

    // Live edit: replace o/r with o/new in events.json while conaryd is idle.
    let updated = std::fs::read_to_string(&events_cfg)
        .unwrap()
        .replace("o/r", "o/new");
    std::fs::write(&events_cfg, updated).unwrap();

    // Removed repo o/r must be refused.
    let removed = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args([
            "flow",
            "kick",
            "o/r",
            "--data",
            data.to_str().unwrap(),
            "--config",
            flow_cfg.to_str().unwrap(),
            "--policy",
            policy_cfg.to_str().unwrap(),
        ])
        .env_clear()
        .env("GITHUB_API_URL", "http://127.0.0.1:1")
        .env("GH_TOKEN", "token")
        .output()
        .unwrap();
    assert!(!removed.status.success(), "removed repo must be refused");

    // Newly added repo o/new must be accepted immediately.
    let added = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args([
            "flow",
            "kick",
            "o/new",
            "--data",
            data.to_str().unwrap(),
            "--config",
            flow_cfg.to_str().unwrap(),
            "--policy",
            policy_cfg.to_str().unwrap(),
        ])
        .env_clear()
        .env("GITHUB_API_URL", "http://127.0.0.1:1")
        .env("GH_TOKEN", "token")
        .output()
        .unwrap();
    assert!(
        added.status.success(),
        "newly added repo should be accepted: {}",
        String::from_utf8_lossy(&added.stderr)
    );
    let work = queue.take(100).unwrap().expect("o/new should be queued");
    assert_eq!(work.repo, "o/new");
}

#[test]
fn flow_kick_refuses_unlisted_repo_when_conaryd_is_running() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let events_cfg = tmp.path().join("events.json");
    write_events_config(&events_cfg, &data);
    let queue = conary_github::events::Queue::open(&data).unwrap();
    queue.set_events_config(&events_cfg).unwrap();

    let flow_cfg = tmp.path().join("flow.json");
    let policy_cfg = tmp.path().join("policy.json");
    std::fs::write(&flow_cfg, "{}").unwrap();
    std::fs::write(&policy_cfg, "{}").unwrap();

    for extra in [
        vec!["--data", data.to_str().unwrap()],
        vec!["--events-config", events_cfg.to_str().unwrap()],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_cn"))
            .args([
                "flow",
                "kick",
                "o/typo",
                "--config",
                flow_cfg.to_str().unwrap(),
                "--policy",
                policy_cfg.to_str().unwrap(),
            ])
            .args(&extra)
            .env_clear()
            .env("GITHUB_API_URL", "http://127.0.0.1:1")
            .env("GH_TOKEN", "token")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{extra:?} must refuse unlisted repo");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("not in the running conaryd's configured repos"),
            "{extra:?}: {stderr}"
        );
    }
    assert!(
        queue.take(100).unwrap().is_none(),
        "unlisted repo must not be enqueued into mailbox_repos"
    );
}

#[test]
fn flow_kick_refuses_while_legacy_export_is_waiting() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let events_cfg = tmp.path().join("events.json");
    write_events_config(&events_cfg, &data);
    let queue = conary_github::events::Queue::open(&data).unwrap();
    queue.set_events_config(&events_cfg).unwrap();
    std::fs::write(data.join("events.json"), "{}").unwrap();

    let flow_cfg = tmp.path().join("flow.json");
    let policy_cfg = tmp.path().join("policy.json");
    std::fs::write(&flow_cfg, "{}").unwrap();
    std::fs::write(&policy_cfg, "{}").unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args([
            "flow",
            "kick",
            "o/r",
            "--data",
            data.to_str().unwrap(),
            "--config",
            flow_cfg.to_str().unwrap(),
            "--policy",
            policy_cfg.to_str().unwrap(),
        ])
        .env_clear()
        .env("GITHUB_API_URL", "http://127.0.0.1:1")
        .env("GH_TOKEN", "token")
        .output()
        .unwrap();
    assert!(!out.status.success(), "must refuse while events.json waits");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("waits to be imported"),
        "expected current() refusal, got: {stderr}"
    );
    assert!(
        queue.take(100).unwrap().is_none(),
        "refused kick must not mutate mailbox_repos"
    );
}
