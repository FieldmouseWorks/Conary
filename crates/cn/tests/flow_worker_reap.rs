//! Regression tests for one-shot detached flow workers inheriting a `.running`
//! flock via stdin (no launcher reaper thread alive).
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use conary_github::events::Queue;
use conary_github::flow::jobs;

#[test]
fn detached_worker_inheriting_running_unlinks_it_after_answer_and_keeps_it_on_error() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let repo_dir = data.join("flow/o/r");
    std::fs::create_dir_all(&repo_dir).unwrap();

    let describe_resp = serde_json::to_string(&conary_core::plugin::Response {
        contract: conary_core::plugin::CONTRACT_V1.into(),
        by: conary_core::plugin::Identity {
            engine: "fixture".into(),
            session: Some("s1".into()),
        },
        execution: None,
        answer: conary_core::plugin::Answer::Describe {
            versions: conary_core::plugin::CONTRACTS.map(String::from).to_vec(),
            kinds: vec![conary_core::plugin::Kind::Fix],
            v2_kinds: Vec::new(),
            v4_kinds: Vec::new(),
            models: Vec::new(),
            capabilities: Some(conary_core::plugin::Capabilities {
                sandbox: conary_core::plugin::Sandbox::None,
                network: false,
                devices: Vec::new(),
                mcp: false,
            }),
            meters: Vec::new(),
        },
    })
    .unwrap();
    let fix_resp = serde_json::to_string(&conary_core::plugin::Response {
        contract: conary_core::plugin::CONTRACT.into(),
        by: conary_core::plugin::Identity {
            engine: "fixture".into(),
            session: Some("s1".into()),
        },
        execution: Some(conary_core::plugin::Executed {
            model: None,
            effort: None,
            context: conary_core::plugin::Context::Fresh,
        }),
        answer: conary_core::plugin::Answer::Fix {
            result: conary_core::plugin::FixResult::Unable {
                why: "fixture".into(),
            },
            answers: Some(Vec::new()),
        },
    })
    .unwrap();

    let plugin = data.join("plugin.sh");
    std::fs::write(
        &plugin,
        format!(
            "#!/bin/sh\nreq=$(cat)\ncase \"$req\" in\n  *'\"describe\"'*)\n    printf '%s\\n' '{describe_resp}'\n    ;;\n  *)\n    printf '%s\\n' '{fix_resp}'\n    ;;\nesac\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&plugin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let now = jobs::now();
    let rec = conary_github::flow::Record {
        sequence: 1,
        ..Default::default()
    };
    std::fs::write(repo_dir.join("3.json"), serde_json::to_vec(&rec).unwrap()).unwrap();
    std::fs::write(repo_dir.join("open"), r#"{"at":1100,"prs":[3]}"#).unwrap();
    let inv = jobs::Invocation {
        executable: plugin,
        task: conary_core::plugin::Task::Fix {
            repo: "o/r".into(),
            pr: 3,
            head: "1111111111111111111111111111111111111111".into(),
            problems: Vec::new(),
        },
        choice: None,
        deadline: now + 60,
        wait_cap: None,
        response_bytes: 65_536,
    };
    std::fs::write(repo_dir.join("3-1.job"), serde_json::to_vec(&inv).unwrap()).unwrap();

    let queue = Queue::open(data).unwrap();
    drop(queue);

    // 1. Spawn `cn flow-worker` inheriting locked `.running` on stdin, with NO reaper thread
    //    (exact setup of `cn flow pass` exiting immediately after launching a worker).
    let job_path = repo_dir.join("3-1.job");
    let running_path = job_path.with_extension("running");
    let running = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&running_path)
        .unwrap();
    running.try_lock().unwrap();
    let log = tempfile::tempfile().unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_cn"))
        .arg("flow-worker")
        .arg(&job_path)
        .stdin(running)
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .status()
        .unwrap();
    assert!(status.success(), "worker failed: {status}");
    assert!(
        !running_path.exists(),
        "detached worker inheriting .running must unlink it after committing its answer"
    );

    // 2. When a detached worker inheriting `.running` fails BEFORE committing an answer
    //    (missing job row), `.running` must stay on disk (unlocked) as the exit signal.
    let missing_job = repo_dir.join("99-1.job");
    let missing_running = missing_job.with_extension("running");
    let running2 = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&missing_running)
        .unwrap();
    running2.try_lock().unwrap();
    let log2 = tempfile::tempfile().unwrap();
    let status2 = Command::new(env!("CARGO_BIN_EXE_cn"))
        .arg("flow-worker")
        .arg(&missing_job)
        .stdin(running2)
        .stdout(log2.try_clone().unwrap())
        .stderr(log2)
        .status()
        .unwrap();
    assert!(!status2.success());
    assert!(
        missing_running.exists(),
        "worker failing without an answer must keep unlocked .running as exit signal"
    );
}
