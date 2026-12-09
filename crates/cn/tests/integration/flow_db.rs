//! `cn flow db` and `cn flow export-legacy`: conaryd's `flow.db` looked
//! into and repaired by hand, each change audited with its `--reason`, a
//! refusal exiting 65 with nothing done, and the mailbox and active flow
//! state handed back for an earlier conaryd.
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
    assert_eq!(status["user_version"], 2);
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
fn every_repair_needs_a_reason_and_is_audited() {
    let dir = data();
    let data = dir.path();
    let out = cn(data, &["db", "mailbox", "clear-limit"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "clap refuses no --reason: {out:?}"
    );
    // Issue #724: `--why` is removed with no alias left behind.
    let old_flag = cn(data, &["db", "mailbox", "clear-limit", "--why", "old flag"]);
    assert_eq!(
        old_flag.status.code(),
        Some(2),
        "clap refuses --why: {old_flag:?}"
    );
    let old_export = cn(data, &["export-legacy", "--why", "old flag"]);
    assert_eq!(
        old_export.status.code(),
        Some(2),
        "clap refuses export-legacy --why: {old_export:?}"
    );
    let err = refused(data, &["db", "mailbox", "clear-limit", "--reason", " "]);
    assert!(err.contains("--reason"), "{err}");

    let cleared = ok(
        data,
        &["db", "mailbox", "clear-limit", "--reason", "reset early"],
    );
    assert_eq!(cleared["cleared_until"], 700);
    let err = refused(data, &["db", "mailbox", "clear-limit", "--reason", "again"]);
    assert!(err.contains("holds no repository"), "{err}");
    let cleared = ok(
        data,
        &[
            "db",
            "mailbox",
            "clear-recovery",
            "o/r",
            "--reason",
            "fixed",
        ],
    );
    assert_eq!(cleared["cleared"]["attempts"], 1);
    ok(data, &["db", "deliveries", "prune", "--reason", "tidy"]);
    ok(
        data,
        &["db", "deliveries", "clear", "--reason", "start over"],
    );
    let checkpoint = ok(data, &["db", "checkpoint", "--reason", "backup"]);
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
    let reason = ["--reason", "hung"];
    let unstick = [&["db", "mailbox", "unstick-running", "o/r"][..], &reason].concat();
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

#[test]
fn records_and_jobs_admin_commands_are_audited_and_refuse_invalid_ops() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let repo_dir = data.join("flow/o/r");
    std::fs::create_dir_all(&repo_dir).unwrap();

    use conary_github::flow::{Job, JobState, Kind, Record, Revision, jobs};
    // Seed open PR #3 (with running job 3-1) and closed PR #4 (with finished job 4-1).
    let rec3 = Record {
        sequence: 1,
        jobs: vec![jobs::Work {
            purpose: jobs::Purpose::Fix(Kind::Findings),
            job: Job {
                id: "3-1".into(),
                revision: Revision {
                    head: "a".repeat(40),
                    base: "b".repeat(40),
                    description: String::new(),
                },
                state: JobState::Running,
                started: 1000,
                repeated: false,
            },
            path: repo_dir.join("3-1.job"),
            deadline: 2000,
            posted: false,
            recipes: Default::default(),
            tree: None,
            slotless: false,
            sized: None,
            wait_cap: None,
            handed: Vec::new(),
            sent: Default::default(),
        }],
        ..Default::default()
    };
    let rec4 = Record {
        sequence: 1,
        jobs: vec![jobs::Work {
            purpose: jobs::Purpose::Proof,
            job: Job {
                id: "4-1".into(),
                revision: Revision {
                    head: "c".repeat(40),
                    base: "b".repeat(40),
                    description: String::new(),
                },
                state: JobState::Done,
                started: 500,
                repeated: false,
            },
            path: repo_dir.join("4-1.job"),
            deadline: 1500,
            posted: true,
            recipes: Default::default(),
            tree: None,
            slotless: false,
            sized: None,
            wait_cap: None,
            handed: Vec::new(),
            sent: Default::default(),
        }],
        ..Default::default()
    };
    std::fs::write(repo_dir.join("3.json"), serde_json::to_vec(&rec3).unwrap()).unwrap();
    std::fs::write(repo_dir.join("4.json"), serde_json::to_vec(&rec4).unwrap()).unwrap();
    std::fs::write(repo_dir.join("open"), r#"{"at":1100,"prs":[3]}"#).unwrap();
    let inv = serde_json::json!({
        "executable": "/bin/true",
        "task": {"kind": "describe"},
        "choice": null,
        "deadline": 2000,
        "response_bytes": 65536
    });
    std::fs::write(repo_dir.join("3-1.job"), inv.to_string()).unwrap();
    std::fs::write(repo_dir.join("4-1.job"), inv.to_string()).unwrap();
    let ans = serde_json::json!({
        "at": 600,
        "waited": 0,
        "result": {"Err": "done"}
    });
    std::fs::write(repo_dir.join("4-1.answer"), ans.to_string()).unwrap();

    // Opening Queue imports legacy flow files into flow.db v2.
    let queue = Queue::open(data).unwrap();
    drop(queue);

    // List & show records/jobs.
    let open_only = ok(data, &["db", "records", "list", "--repo", "o/r"]);
    assert_eq!(open_only.as_array().unwrap().len(), 1);
    assert_eq!(open_only[0]["pr"], 3);
    let all_records = ok(data, &["db", "records", "list", "--repo", "o/r", "--all"]);
    assert_eq!(all_records.as_array().unwrap().len(), 2);
    let show3 = ok(data, &["db", "records", "show", "o/r", "3"]);
    assert_eq!(show3["open"], true);

    let active_jobs = ok(
        data,
        &["db", "jobs", "list", "--repo", "o/r", "--state", "running"],
    );
    assert_eq!(active_jobs.as_array().unwrap().len(), 1);
    assert_eq!(active_jobs[0]["job_id"], "o/r#3-1");
    let show_job = ok(data, &["db", "jobs", "show", "o/r#3-1"]);
    assert_eq!(show_job["state"], "running");

    // Refusals (exit 65) on invalid operations:
    assert!(
        refused(
            data,
            &["db", "records", "reopen", "o/r", "3", "--reason", "open"]
        )
        .contains("already open")
    );
    assert!(
        refused(
            data,
            &["db", "records", "delete", "o/r", "3", "--reason", "active"]
        )
        .contains("active")
    );
    assert!(
        refused(
            data,
            &["db", "jobs", "cancel", "o/r#4-1", "--reason", "done"]
        )
        .contains("already ended")
    );
    assert!(
        refused(
            data,
            &["db", "jobs", "delete", "o/r#3-1", "--reason", "active"]
        )
        .contains("active")
    );
    // Missing or blank --reason refused.
    assert_eq!(
        cn(data, &["db", "jobs", "cancel", "o/r#3-1"]).status.code(),
        Some(2)
    );
    assert!(
        refused(data, &["db", "jobs", "cancel", "o/r#3-1", "--reason", "  "]).contains("--reason")
    );

    // Valid audited mutations: cancel running job, reopen closed PR, delete closed job/record, prune.
    let cancelled = ok(
        data,
        &[
            "db",
            "jobs",
            "cancel",
            "o/r#3-1",
            "--reason",
            "operator stop",
        ],
    );
    assert_eq!(cancelled["cancelled"], "o/r#3-1");
    assert_eq!(
        ok(data, &["db", "jobs", "show", "o/r#3-1"])["cancel_reason"],
        "operator"
    );

    let reopened = ok(
        data,
        &["db", "records", "reopen", "o/r", "4", "--reason", "recheck"],
    );
    assert_eq!(reopened["reopened"], "o/r#4");
    assert_eq!(
        ok(data, &["db", "records", "show", "o/r", "4"])["open"],
        true
    );
    // Delete finished job on open PR is refused.
    assert!(
        refused(
            data,
            &["db", "jobs", "delete", "o/r#4-1", "--reason", "open pr"]
        )
        .contains("open PR")
    );

    // Prune with --older-than-days 0 works and audits.
    ok(
        data,
        &[
            "db",
            "records",
            "prune",
            "--older-than-days",
            "14",
            "--reason",
            "retention",
        ],
    );
    ok(
        data,
        &[
            "db",
            "jobs",
            "prune",
            "--older-than-days",
            "14",
            "--reason",
            "retention",
        ],
    );

    let audit = ok(data, &["db", "audit", "--limit", "10"]);
    let actions: Vec<&str> = audit
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    assert!(actions.contains(&"cancel-job"), "{actions:?}");
    assert!(actions.contains(&"reopen-record"), "{actions:?}");
    assert!(actions.contains(&"prune-records"), "{actions:?}");
    assert!(actions.contains(&"prune-jobs"), "{actions:?}");
}

fn fixture_plugin_responses() -> (String, String) {
    let describe = serde_json::to_string(&conary_core::plugin::Response {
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
    let fix = serde_json::to_string(&conary_core::plugin::Response {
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
    (describe, fix)
}

#[test]
fn real_process_worker_leaves_zero_sidecar_files_and_caps_log_tail_at_64kib() {
    use conary_github::events::store::LOG_TAIL_MAX;
    use conary_github::flow::jobs::{self, Launch};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Condvar, Mutex};

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let repo_dir = data.join("flow/o/r");
    std::fs::create_dir_all(&repo_dir).unwrap();

    let started = data.join("started.flag");
    let release = data.join("release.go");
    let plugin = data.join("plugin.sh");
    let (describe_resp, fix_resp) = fixture_plugin_responses();
    let script = format!(
        "#!/bin/sh\n\
         req=$(cat)\n\
         case \"$req\" in\n\
           *'\"describe\"'*)\n\
             printf '%s\\n' '{describe_resp}'\n\
             exit 0\n\
             ;;\n\
         esac\n\
         head -c 90000 /dev/zero | tr '\\0' 'Z' >&2\n\
         printf 'END-TAIL\\n' >&2\n\
         touch '{}'\n\
         while [ ! -f '{}' ]; do sleep 0.02; done\n\
         printf '%s\\n' '{fix_resp}'\n",
        started.display(),
        release.display(),
    );
    std::fs::write(&plugin, script).unwrap();
    std::fs::set_permissions(&plugin, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Seed PR #3 and job 3-1 via legacy import into flow.db v2.
    let job_path = repo_dir.join("3-1.job");
    let rec = conary_github::flow::Record {
        sequence: 1,
        jobs: vec![jobs::Work {
            purpose: jobs::Purpose::Fix(conary_github::flow::Kind::Findings),
            job: conary_github::flow::Job {
                id: "3-1".into(),
                revision: conary_github::flow::Revision {
                    head: "a".repeat(40),
                    base: "b".repeat(40),
                    description: String::new(),
                },
                state: conary_github::flow::JobState::Running,
                started: 1000,
                repeated: false,
            },
            path: job_path.clone(),
            deadline: jobs::now() + 60,
            posted: false,
            recipes: Default::default(),
            tree: None,
            slotless: false,
            sized: None,
            wait_cap: None,
            handed: Vec::new(),
            sent: Default::default(),
        }],
        ..Default::default()
    };
    let inv = serde_json::json!({
        "executable": plugin,
        "task": {"kind": "fix", "repo": "o/r", "pr": 3, "head": "a".repeat(40), "problems": []},
        "choice": null,
        "deadline": jobs::now() + 60,
        "response_bytes": 65536
    });
    std::fs::write(repo_dir.join("3.json"), serde_json::to_vec(&rec).unwrap()).unwrap();
    std::fs::write(repo_dir.join("open"), r#"{"at":1000,"prs":[3]}"#).unwrap();
    std::fs::write(&job_path, inv.to_string()).unwrap();
    let _queue = Queue::open(data).unwrap();
    // Clean up migrated legacy files so we can assert zero lingering sidecars after Process::launch.
    for entry in std::fs::read_dir(&repo_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.file_name()
            .unwrap()
            .to_string_lossy()
            .contains(".migrated")
        {
            std::fs::remove_file(p).unwrap();
        }
    }

    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let done_cb = Arc::clone(&done);
    let launcher = jobs::Process {
        worker: std::path::PathBuf::from(env!("CARGO_BIN_EXE_cn")),
        ended: Some(Arc::new(move || {
            let (lock, cvar) = &*done_cb;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        })),
    };
    launcher.launch(&job_path).unwrap();

    // Wait for child plugin to start; assert `.running` exists & alive == true in `cn flow db jobs show`.
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !started.exists() {
        assert!(std::time::Instant::now() < limit, "worker never started");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(job_path.with_extension("running").exists());
    let live = ok(data, &["db", "jobs", "show", "o/r#3-1"]);
    assert_eq!(live["alive"], true);

    // Let worker finish and wait for reap callback.
    std::fs::write(&release, b"go").unwrap();
    let (lock, cvar) = &*done;
    let mut finished = lock.lock().unwrap();
    while !*finished {
        let (guard, timeout) = cvar
            .wait_timeout(finished, std::time::Duration::from_secs(10))
            .unwrap();
        assert!(!timeout.timed_out(), "worker never exited");
        finished = guard;
    }

    // Zero sidecar files linger in data/flow/o/r!
    let leftovers: Vec<String> = std::fs::read_dir(&repo_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        leftovers.is_empty(),
        "no sidecar files may linger after worker exit: {leftovers:?}"
    );

    // `cn flow db jobs show` returns completed answer and 64 KiB-capped log_tail.
    let shown = ok(data, &["db", "jobs", "show", "o/r#3-1"]);
    assert_eq!(shown["state"], "done", "shown={shown}");
    assert_eq!(shown["alive"], false);
    assert!(shown["answer"].is_object());
    let tail = shown["log_tail"].as_str().expect("log_tail populated");
    assert!(tail.len() <= LOG_TAIL_MAX, "tail len={}", tail.len());
    assert!(tail.ends_with("END-TAIL\n"), "tail={tail}");
}

#[test]
fn delete_and_prune_refuse_open_or_uncleaned_records() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let repo_dir = data.join("flow/o/r");
    std::fs::create_dir_all(&repo_dir).unwrap();

    let landing_json = |head: &str| {
        serde_json::json!({
            "head": head,
            "target": "main",
            "revision": null,
            "base": "base-0",
            "accepted": false,
            "retry": false
        })
    };
    let rec_open = conary_github::flow::Record {
        sequence: 1,
        ..Default::default()
    };
    let mut rec_live = conary_github::flow::Record::default();
    rec_live.live.insert(conary_github::flow::Grant::new(
        "head-11",
        conary_github::flow::SETTLED,
    ));
    let mut rec_cleanup = conary_github::flow::Record::default();
    rec_cleanup.cleanup.insert(conary_github::flow::Grant::new(
        "head-12",
        conary_github::flow::SETTLED,
    ));
    let mut rec_landing = serde_json::to_value(conary_github::flow::Record::default()).unwrap();
    rec_landing["landing"] = landing_json("head-13");
    let mut rec_pending = serde_json::to_value(conary_github::flow::Record::default()).unwrap();
    rec_pending["pending"] = serde_json::json!([landing_json("head-14")]);
    let mut rec_dispatch = serde_json::to_value(conary_github::flow::Record::default()).unwrap();
    rec_dispatch["dispatches"] = serde_json::json!([{
        "check": "heavy",
        "workflow": "heavy.yml",
        "git_ref": "main",
        "head": "head-15",
        "dispatch_id": "d-15",
        "sent_at": 100,
        "run": null,
        "cancel_asked": null,
        "cancel_attempted": null,
        "vacated": false
    }]);
    let rec_clean_delete = conary_github::flow::Record::default();
    let rec_clean_prune = conary_github::flow::Record::default();

    for (pr, rec) in [
        (10u64, &rec_open),
        (11, &rec_live),
        (12, &rec_cleanup),
        (17, &rec_clean_delete),
        (18, &rec_clean_prune),
    ] {
        std::fs::write(
            repo_dir.join(format!("{pr}.json")),
            serde_json::to_vec(rec).unwrap(),
        )
        .unwrap();
    }
    for (pr, rec) in [
        (13u64, &rec_landing),
        (14, &rec_pending),
        (15, &rec_dispatch),
    ] {
        std::fs::write(
            repo_dir.join(format!("{pr}.json")),
            serde_json::to_vec(rec).unwrap(),
        )
        .unwrap();
    }
    // Only PR 10 is open; PRs 11..=18 are imported as closed (`open = 0`).
    std::fs::write(repo_dir.join("open"), r#"{"at":1100,"prs":[10]}"#).unwrap();

    let inv = serde_json::json!({
        "executable": "/bin/true",
        "task": {"kind": "describe"},
        "choice": null,
        "deadline": 2000,
        "response_bytes": 65536
    });
    let ans = serde_json::json!({
        "at": 100,
        "waited": 0,
        "result": {"Err": "done"}
    });
    for pr in [11u64, 17, 18] {
        std::fs::write(repo_dir.join(format!("{pr}-1.job")), inv.to_string()).unwrap();
        std::fs::write(repo_dir.join(format!("{pr}-1.answer")), ans.to_string()).unwrap();
    }

    let queue = Queue::open(data).unwrap();
    drop(queue);

    // Open PR without any jobs must be refused (exit 65).
    assert!(
        refused(
            data,
            &["db", "records", "delete", "o/r", "10", "--reason", "open"]
        )
        .contains("open")
    );
    // Closed PRs with granted live permissions, pending cleanup, landing/pending, or dispatches must be refused.
    assert!(
        refused(
            data,
            &["db", "records", "delete", "o/r", "11", "--reason", "live"]
        )
        .contains("live")
    );
    assert!(
        refused(
            data,
            &[
                "db", "records", "delete", "o/r", "12", "--reason", "cleanup"
            ]
        )
        .contains("cleanup")
    );
    assert!(
        refused(
            data,
            &[
                "db", "records", "delete", "o/r", "13", "--reason", "landing"
            ]
        )
        .contains("landing")
    );
    assert!(
        refused(
            data,
            &[
                "db", "records", "delete", "o/r", "14", "--reason", "pending"
            ]
        )
        .contains("landing")
    );
    assert!(
        refused(
            data,
            &[
                "db",
                "records",
                "delete",
                "o/r",
                "15",
                "--reason",
                "dispatches"
            ]
        )
        .contains("dispatches")
    );
    // Deleting a finished job on an uncleaned closed PR is also refused.
    assert!(
        refused(
            data,
            &["db", "jobs", "delete", "o/r#11-1", "--reason", "uncleaned"]
        )
        .contains("live")
    );

    // Deleting a clean closed PR record and its finished job succeeds.
    let deleted_rec = ok(
        data,
        &["db", "records", "delete", "o/r", "17", "--reason", "clean"],
    );
    assert_eq!(deleted_rec["deleted"], "o/r#17");
    let deleted_job = ok(
        data,
        &["db", "jobs", "delete", "o/r#17-1", "--reason", "clean"],
    );
    assert_eq!(deleted_job["deleted"], "o/r#17-1");

    // Pruning records and jobs with --older-than-days 0 prunes ONLY clean closed PR 18 and its job 18-1.
    let pruned_records = ok(
        data,
        &[
            "db",
            "records",
            "prune",
            "--older-than-days",
            "0",
            "--reason",
            "retention",
        ],
    );
    assert_eq!(pruned_records["pruned"], 1);
    let pruned_jobs = ok(
        data,
        &[
            "db",
            "jobs",
            "prune",
            "--older-than-days",
            "0",
            "--reason",
            "retention",
        ],
    );
    assert_eq!(pruned_jobs["pruned"], 1);

    let remaining_prs: Vec<u64> = ok(data, &["db", "records", "list", "--repo", "o/r", "--all"])
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["pr"].as_u64().unwrap())
        .collect();
    assert_eq!(remaining_prs, vec![10, 11, 12, 13, 14, 15]);
    let remaining_jobs: Vec<String> = ok(data, &["db", "jobs", "list", "--repo", "o/r"])
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["job_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(remaining_jobs, vec!["o/r#11-1"]);
}

#[test]
fn detached_worker_without_reaper_persists_plugin_logs_to_flow_db() {
    use conary_github::events::store::LOG_TAIL_MAX;
    use conary_github::flow::jobs;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let repo_dir = data.join("flow/o/r");
    std::fs::create_dir_all(&repo_dir).unwrap();

    // 1. Successful plugin emitting >64 KiB + sentinel to stderr.
    let ok_plugin = data.join("ok-plugin.sh");
    let (describe_resp, fix_resp) = fixture_plugin_responses();
    std::fs::write(
        &ok_plugin,
        format!(
            "#!/bin/sh\nreq=$(cat)\ncase \"$req\" in\n  *'\"describe\"'*)\n    printf '%s\\n' '{describe_resp}'\n    ;;\n  *)\n    dd if=/dev/zero bs=1024 count=80 2>/dev/null | tr '\\0' 'L' >&2\n    printf '\\nDETACHED-LOG-END\\n' >&2\n    printf '%s\\n' '{fix_resp}'\n    ;;\nesac\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ok_plugin, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 2. Failing plugin emitting stderr before exiting non-zero.
    let fail_plugin = data.join("fail-plugin.sh");
    std::fs::write(
        &fail_plugin,
        format!(
            "#!/bin/sh\nreq=$(cat)\ncase \"$req\" in\n  *'\"describe\"'*)\n    printf '%s\\n' '{describe_resp}'\n    ;;\n  *)\n    printf 'DETACHED-FAIL-TAIL\\n' >&2\n    exit 1\n    ;;\nesac\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fail_plugin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let now = jobs::now();
    for (pr, plugin) in [(3u64, &ok_plugin), (4u64, &fail_plugin)] {
        let rec = conary_github::flow::Record {
            sequence: 1,
            ..Default::default()
        };
        std::fs::write(
            repo_dir.join(format!("{pr}.json")),
            serde_json::to_vec(&rec).unwrap(),
        )
        .unwrap();
        let inv = jobs::Invocation {
            executable: plugin.clone(),
            task: conary_core::plugin::Task::Fix {
                repo: "o/r".into(),
                pr,
                head: "1111111111111111111111111111111111111111".into(),
                problems: Vec::new(),
            },
            choice: None,
            deadline: now + 60,
            wait_cap: None,
            response_bytes: 65_536,
        };
        std::fs::write(
            repo_dir.join(format!("{pr}-1.job")),
            serde_json::to_vec(&inv).unwrap(),
        )
        .unwrap();
    }
    std::fs::write(repo_dir.join("open"), r#"{"at":1100,"prs":[3,4]}"#).unwrap();

    let queue = Queue::open(data).unwrap();
    drop(queue);

    // Spawn each worker directly WITHOUT a launcher reaper thread (simulating
    // `cn flow pass` exiting immediately or `conaryd` restarting mid-job).
    for pr in [3u64, 4u64] {
        let job_path = repo_dir.join(format!("{pr}-1.job"));
        let log = tempfile::tempfile().unwrap();
        let status = Command::new(env!("CARGO_BIN_EXE_cn"))
            .arg("flow-worker")
            .arg(&job_path)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .status()
            .unwrap();
        assert!(status.success(), "worker for PR {pr} failed: {status}");
    }

    // Zero `.log` or sidecar files linger in data/flow/o/r (only pre-existing `.migrated` backups).
    let leftovers: Vec<String> = std::fs::read_dir(&repo_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| !name.ends_with(".migrated"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "no sidecar or .log files may linger: {leftovers:?}"
    );

    let shown3 = ok(data, &["db", "jobs", "show", "o/r#3-1"]);
    assert_eq!(shown3["state"], "done", "shown3={shown3}");
    let tail3 = shown3["log_tail"]
        .as_str()
        .expect("detached worker must persist log_tail for completed job");
    assert!(tail3.len() <= LOG_TAIL_MAX, "tail3 len={}", tail3.len());
    assert!(tail3.ends_with("DETACHED-LOG-END\n"), "tail3={tail3}");

    let shown4 = ok(data, &["db", "jobs", "show", "o/r#4-1"]);
    assert_eq!(shown4["state"], "failed", "shown4={shown4}");
    let tail4 = shown4["log_tail"]
        .as_str()
        .expect("detached worker must persist log_tail for failed job");
    assert!(tail4.contains("DETACHED-FAIL-TAIL\n"), "tail4={tail4}");
}
