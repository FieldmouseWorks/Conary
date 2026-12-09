//! `cn gate-reuse covers`: one JSON line and exit 0 whatever it answers,
//! exit 2 for arguments that don't read, and nothing written anywhere it
//! reads (FieldmouseWorks/Conary#707).
use std::path::Path;
use std::process::{Command, Output};

const COMMIT: &str = "00000000000000000000000000000000000000c1";
const TREE: &str = "00000000000000000000000000000000000000d1";

fn covers(ledger: &Path, config: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["gate-reuse", "covers", "--config"])
        .arg(config)
        .arg("--ledger")
        .arg(ledger)
        .args([
            "--repo",
            "example/project",
            "--commit",
            COMMIT,
            "--tree",
            TREE,
        ])
        .args(extra)
        .env_remove("CONARY_GATE_REUSE_CONFIG")
        .output()
        .unwrap()
}

/// Every path under `dir`, with its length and modification time.
fn listing(dir: &Path) -> Vec<(String, u64, std::time::SystemTime)> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let meta = entry.metadata().unwrap();
        all.push((
            entry.path().display().to_string(),
            meta.len(),
            meta.modified().unwrap(),
        ));
        if meta.is_dir() {
            all.extend(listing(&entry.path()));
        }
    }
    all.sort();
    all
}

/// One line of JSON on stdout, exit 0: its object.
fn answered(output: &Output) -> serde_json::Value {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    serde_json::from_str(&stdout).unwrap()
}

#[test]
fn whatever_it_answers_it_prints_one_line_exits_0_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("ledger");
    std::fs::create_dir(&ledger).unwrap();
    std::fs::write(ledger.join("log"), "").unwrap();
    let config = dir.path().join("gate-reuse.json");
    let before = listing(dir.path());

    // No configuration to read.
    let v = answered(&covers(&ledger, &config, &["--checks", "crates"]));
    assert_eq!(v["evidence"], "unknown", "{v}");
    assert!(v["why"].as_str().unwrap().contains("configuration"), "{v}");
    assert_eq!(v.as_object().unwrap().len(), 2, "{v}");

    // One that reads, over a GitHub that isn't there.
    std::fs::write(
        &config,
        serde_json::json!({
            "listen": "127.0.0.1:8091",
            "repos": ["example/project"],
            "token_command": "echo a-token",
            "signer": "example/ci/.github/workflows/gate.yml",
            "api": "http://127.0.0.1:9",
        })
        .to_string(),
    )
    .unwrap();
    let before_config = listing(dir.path());
    let v = answered(&covers(&ledger, &config, &["--checks", "crates,vm-tests"]));
    assert_eq!(v["evidence"], "unknown", "{v}");
    assert!(!v.to_string().contains("a-token"), "{v}");
    // A repository the configuration doesn't name.
    let output = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["gate-reuse", "covers", "--config"])
        .arg(&config)
        .arg("--ledger")
        .arg(&ledger)
        .args([
            "--repo",
            "example/other",
            "--commit",
            COMMIT,
            "--tree",
            TREE,
        ])
        .args(["--checks", "crates"])
        .output()
        .unwrap();
    let v = answered(&output);
    assert_eq!(v["evidence"], "unknown", "{v}");

    assert_eq!(listing(dir.path()), before_config);
    assert_eq!(before.len() + 1, before_config.len());
}

#[test]
fn arguments_that_dont_read_exit_2() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gate-reuse.json");
    for extra in [
        &[][..],
        &["--checks", ""],
        &["--checks", "crates,"],
        &["--checks", "crates, vm-tests"],
    ] {
        let output = covers(dir.path(), &config, extra);
        assert_eq!(output.status.code(), Some(2), "{extra:?}");
        assert!(output.stdout.is_empty(), "{extra:?}");
    }
    for (flag, value) in [
        ("--commit", "main"),
        ("--tree", &COMMIT.to_uppercase()),
        ("--repo", "not-a-repo"),
    ] {
        let mut args = vec![
            "gate-reuse",
            "covers",
            "--repo",
            "example/project",
            "--commit",
            COMMIT,
            "--tree",
            TREE,
            "--checks",
            "crates",
            "--config",
        ];
        args.push(config.to_str().unwrap());
        let at = args.iter().position(|a| *a == flag).unwrap();
        args[at + 1] = value;
        let output = Command::new(env!("CARGO_BIN_EXE_cn"))
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{flag} {value}");
        assert!(output.stdout.is_empty(), "{flag} {value}");
    }
}
