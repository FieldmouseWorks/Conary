//! `flow.db` schema v2 runtime behavior:
//! - 14-day retention pruning (indexed, never pruning open PRs or active/unreaped jobs)
//!   and daily-on-idle `wal_checkpoint(TRUNCATE)`,
//! - open-PR-only loading in `Pass::run` and no-op `review-settled`/`waiting:*` suppression,
//! - zero lingering sidecars, ephemeral `.running` flock, 64 KiB `log_tail` cap, and
//!   disk-resident pause/`events.lock` files.
use super::events_store_v2::{sample_completion, sample_invocation, sample_record, save_work};
use super::flow_pass_case::{Case, REPO};
use super::head;
use crate::events::Queue;
use crate::events::store::{self, FlowDb, LOG_TAIL_MAX, RETENTION};
use crate::flow::jobs::{self, Invocation};
use crate::flow::{self, Data, Pause, Scope};
use crate::sim::Call;
use conary_core::plugin::{self, Answer, FixResult, Identity, Response, Task};
use rusqlite::Connection;
use std::os::unix::fs::PermissionsExt;

/// 14-day automatic retention pruning: uses indexes (`EXPLAIN QUERY PLAN`),
/// prunes only >14d closed PRs with no active jobs and >14d finished jobs of
/// non-open PRs, never prunes open PRs or active jobs, and runs daily-on-idle
/// `wal_checkpoint(TRUNCATE)`.
#[test]
fn retention_pruning_enforces_14_days_uses_indexes_and_never_prunes_open_or_active() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let queue = Queue::open(data).unwrap();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let ds = Data::open(data, &repo).unwrap();
    let now = 20_000_000u64;
    let old = now - RETENTION - 10;
    let recent = now - RETENTION + 600;

    // PR 1: open PR with a finished job older than 14d -> NEVER pruned.
    let j1 = ds.job_path(1, 1);
    let r1 = sample_record(1, 1, j1.clone(), old);
    save_work(
        &ds,
        "owner/repo",
        1,
        &r1,
        &r1.jobs[0],
        &sample_invocation(old + 100),
    );
    // PR 2: closed >14d ago, finished job >14d ago -> BOTH pruned.
    let j2 = ds.job_path(2, 1);
    let r2 = sample_record(2, 1, j2.clone(), old);
    save_work(
        &ds,
        "owner/repo",
        2,
        &r2,
        &r2.jobs[0],
        &sample_invocation(old + 100),
    );
    // PR 3: closed <14d ago, finished job <14d ago -> BOTH kept.
    let j3 = ds.job_path(3, 1);
    let r3 = sample_record(3, 1, j3.clone(), recent);
    save_work(
        &ds,
        "owner/repo",
        3,
        &r3,
        &r3.jobs[0],
        &sample_invocation(recent + 100),
    );
    // PR 4: closed >14d ago, but STILL has an active/unreaped job (`ended_at IS NULL`) -> BOTH kept.
    let j4 = ds.job_path(4, 1);
    let r4 = sample_record(4, 1, j4.clone(), old);
    save_work(
        &ds,
        "owner/repo",
        4,
        &r4,
        &r4.jobs[0],
        &sample_invocation(old + 100),
    );
    drop(ds);

    jobs::test_db::write_answer(&j1, &sample_completion(old, 0));
    jobs::test_db::write_answer(&j2, &sample_completion(old, 0));
    jobs::test_db::write_answer(&j3, &sample_completion(recent, 0));
    // Set closed_at timestamps directly for PRs 2, 3, 4.
    {
        let conn = Connection::open(store::path(data)).unwrap();
        conn.execute(
            "UPDATE pr_records SET open = 0, closed_at = ?1 WHERE pr IN (2, 4)",
            rusqlite::params![old as i64],
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_records SET open = 0, closed_at = ?1 WHERE pr = 3",
            rusqlite::params![recent as i64],
        )
        .unwrap();

        // Assert EXPLAIN QUERY PLAN uses the dedicated retention indexes.
        let plan_records: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN
                 SELECT repo, pr FROM pr_records
                 WHERE open = 0 AND closed_at IS NOT NULL AND closed_at <= ?1",
                rusqlite::params![old as i64],
                |r| r.get(3),
            )
            .unwrap();
        assert!(
            plan_records.contains("pr_records_open_closed_at"),
            "expected pr_records_open_closed_at index, got: {plan_records}"
        );
        let plan_jobs: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN
                 SELECT repo, pr, seq FROM jobs
                 WHERE ended_at IS NOT NULL AND ended_at <= ?1",
                rusqlite::params![old as i64],
                |r| r.get(3),
            )
            .unwrap();
        assert!(
            plan_jobs.contains("jobs_ended_at"),
            "expected jobs_ended_at index, got: {plan_jobs}"
        );
    }

    // Run automatic upkeep (idle triggers daily wal_checkpoint(TRUNCATE)).
    queue.upkeep_at(now);
    drop(queue);

    let db = FlowDb::open(data).unwrap();
    let prs: Vec<u64> = db
        .list_records(Some("owner/repo"), true)
        .unwrap()
        .into_iter()
        .map(|r| r.pr)
        .collect();
    assert_eq!(prs, vec![1, 3, 4], "only PR 2 should be pruned");

    let mut job_ids: Vec<String> = db
        .list_jobs(Some("owner/repo"), None, None)
        .unwrap()
        .into_iter()
        .map(|j| j.job_id)
        .collect();
    job_ids.sort();
    assert_eq!(
        job_ids,
        vec!["owner/repo#1-1", "owner/repo#3-1", "owner/repo#4-1"],
        "only PR 2's finished job should be pruned"
    );

    // Daily-on-idle checkpoint recorded its timestamp in schema_meta.
    let conn = Connection::open(store::path(data)).unwrap();
    let ckpt: String = conn
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'last_checkpoint_at'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ckpt, now.to_string());
}

/// Open-PR-only loading in `Pass::run` and suppression of repeated no-op
/// `review-settled` status and `waiting:*` label writes.
#[test]
fn open_pr_only_loading_and_noop_github_write_suppression() {
    let c = Case::new();
    let now = jobs::now();
    // Put a closed PR #99 with corrupt record_json in pr_records (`open = 0`):
    // a normal `Pass::run(..., None, ...)` MUST NOT touch it.
    let _ = Data::open(c.dir.path(), &REPO.parse().unwrap()).unwrap();
    {
        let conn = Connection::open(store::path(c.dir.path())).unwrap();
        conn.execute(
            "INSERT INTO pr_records (repo, pr, open, closed_at, sequence, record_json, updated_at)
             VALUES (?1, 99, 0, ?2, 0, '{corrupt closed pr', ?2)",
            rusqlite::params![REPO.to_lowercase(), now as i64],
        )
        .unwrap();
    }

    // Pass 1 on open PR #3 (waiting on review): writes status + stage label once.
    let r1 = c.pass(now, false);
    assert_eq!(r1.len(), 1);
    assert_eq!(r1[0].pr, 3);
    assert_eq!(r1[0].error, None);
    let statuses_after_1 = c.hub.count(Call::FlowStatus);
    let stages_after_1 = c.hub.count(Call::FlowStage);
    assert!(statuses_after_1 >= 1);
    assert!(stages_after_1 >= 1);

    // Pass 2 with unchanged review-settled status and waiting:* label: suppressed!
    let r2 = c.pass(now + 10, false);
    assert_eq!(r2.len(), 1);
    assert_eq!(r2[0].error, None);
    assert_eq!(
        c.hub.count(Call::FlowStatus),
        statuses_after_1,
        "unchanged review-settled status must not be rewritten"
    );
    assert_eq!(
        c.hub.count(Call::FlowStage),
        stages_after_1,
        "unchanged waiting:* stage label must not be rewritten"
    );

    // If GitHub's label drifts, the next pass DOES restore it.
    c.hub.label(REPO, 3, &[]);
    c.pass(now + 20, false);
    assert_eq!(c.hub.count(Call::FlowStage), stages_after_1 + 1);
}

/// Every `review-settled` status write records and updates `last_status_stage`
/// across stage transitions (including `pending` -> `pending` and `pending` ->
/// `success`), so `cn flow status` always reports the stage of the last status.
#[test]
fn status_writes_record_and_update_last_status_stage_across_transitions() {
    let mut c = Case::new();
    c.config.settings.train = true;
    let repo: conary_core::op::Repo = REPO.parse().unwrap();
    let now = jobs::now();

    let inspect = |at: u64| {
        store::status::inspect(&store::status::Query {
            data: c.dir.path(),
            repo: &repo,
            pr: Some(3),
            config: Some(&c.config),
            index_dir: &c.dir.path().join("no-index"),
            socket: None,
            now: at,
        })
        .unwrap()
    };

    // Pass 1: PR #3 waits on review -> writes pending `review-settled` with stage "review".
    let r1 = c.pass(now, false);
    assert_eq!(r1[0].error, None);
    let s1 = inspect(now);
    let st1 = s1.details[0]
        .last_status
        .as_ref()
        .expect("last_status recorded on pass 1");
    assert_eq!(st1.settled, Some(false));
    assert_eq!(st1.stage.as_deref(), Some("review"));

    // Pass 2: clean review, required check in progress -> stage transitions to "proof".
    c.clean_review();
    c.hub.put_checks(
        &head(3),
        serde_json::json!([{"id": 1, "name": "check", "status": "in_progress", "conclusion": null}]),
    );
    let r2 = c.pass(now + 10, false);
    assert_eq!(r2[0].error, None);
    let s2 = inspect(now + 10);
    let st2 = s2.details[0]
        .last_status
        .as_ref()
        .expect("last_status recorded on pass 2");
    assert_eq!(st2.settled, Some(false));
    assert_eq!(st2.stage.as_deref(), Some("proof"));

    // Pass 3: CI passes -> joins train and writes `review-settled` = success with stage "train".
    c.good_ci(&head(3));
    let r3 = c.pass(now + 20, false);
    assert_eq!(r3[0].error, None);
    let s3 = inspect(now + 20);
    let st3 = s3.details[0]
        .last_status
        .as_ref()
        .expect("last_status recorded on pass 3");
    assert_eq!(st3.settled, Some(true));
    assert_eq!(st3.stage.as_deref(), Some("train"));
}

/// Worker execution against `flow.db` v2:
/// - holds an ephemeral kernel-`flock`ed `.running` file while alive,
/// - leaves ZERO `.job`/`.answer`/`.cancel`/`.wait`/`.log`/`.running`/`.waiting`
///   files on disk once it finishes,
/// - writes `answer_json` into `flow.db` and caps `log_tail` at 64 KiB,
/// - leaves pause files and `events.lock` on disk.
#[test]
fn worker_leaves_zero_sidecar_files_uses_ephemeral_running_flock_and_caps_log_tail_at_64kib() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();

    let release = data.join("release.go");
    let started = data.join("started.flag");
    let plugin_path = data.join("plugin.sh");
    let describe_resp = serde_json::to_string(&Response {
        contract: plugin::CONTRACT_V1.into(),
        by: Identity {
            engine: "fixture".into(),
            session: Some("s1".into()),
        },
        execution: None,
        answer: Answer::Describe {
            versions: plugin::CONTRACTS.map(String::from).to_vec(),
            kinds: vec![plugin::Kind::Fix],
            v2_kinds: Vec::new(),
            v4_kinds: Vec::new(),
            models: Vec::new(),
            capabilities: Some(plugin::Capabilities {
                sandbox: plugin::Sandbox::None,
                network: false,
                devices: Vec::new(),
                mcp: false,
            }),
            meters: Vec::new(),
        },
    })
    .unwrap();
    let fix_resp = serde_json::to_string(&Response {
        contract: plugin::CONTRACT.into(),
        by: Identity {
            engine: "fixture".into(),
            session: Some("s1".into()),
        },
        execution: Some(plugin::Executed {
            model: None,
            effort: None,
            context: plugin::Context::Fresh,
        }),
        answer: Answer::Fix {
            result: FixResult::Unable {
                why: "fixture".into(),
            },
            answers: Some(Vec::new()),
        },
    })
    .unwrap();
    let script = format!(
        "#!/bin/sh\n\
         req=$(cat)\n\
         case \"$req\" in\n\
           *'\"describe\"'*)\n\
             printf '%s\\n' '{describe_resp}'\n\
             exit 0\n\
             ;;\n\
         esac\n\
         touch '{}'\n\
         while [ ! -f '{}' ]; do sleep 0.02; done\n\
         printf '%s\\n' '{fix_resp}'\n",
        started.display(),
        release.display(),
    );
    std::fs::write(&plugin_path, script).unwrap();
    std::fs::set_permissions(&plugin_path, std::fs::Permissions::from_mode(0o700)).unwrap();

    let queue = Queue::open(data).unwrap();
    assert!(data.join(store::LOCK).exists(), "events.lock stays on disk");
    flow::pause::pause(
        data,
        &repo,
        &Pause {
            scope: Scope::Repository,
            reason: "check pause file stays".into(),
            at: 1,
        },
    )
    .unwrap();
    let pause_file = data.join("flow/owner/repo/pause");
    assert!(pause_file.exists(), "pause file stays on disk");
    flow::pause::resume(data, &repo).unwrap();

    let ds = Data::open(data, &repo).unwrap();
    let now = jobs::now();
    let job_path = ds.job_path(3, 1);
    let rec = sample_record(3, 1, job_path.clone(), now);
    let inv = Invocation {
        executable: plugin_path.clone(),
        task: Task::Fix {
            repo: "owner/repo".into(),
            pr: 3,
            head: head(3),
            problems: Vec::new(),
        },
        choice: None,
        deadline: now + 60,
        wait_cap: None,
        response_bytes: 65_536,
    };
    save_work(&ds, "owner/repo", 3, &rec, &rec.jobs[0], &inv);
    drop(ds);

    let launcher_path = job_path.clone();
    let handle = std::thread::spawn(move || {
        jobs::worker(&launcher_path).unwrap();
    });

    // Wait until the plugin has started and confirm `.running` flock is held.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !started.exists() {
        if handle.is_finished() {
            let ans = jobs::test_db::read_answer_raw(&job_path);
            panic!("worker exited before starting plugin: answer={ans:?}");
        }
        assert!(std::time::Instant::now() < deadline, "plugin never started");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        jobs::running_flock_held(&job_path),
        ".running flock must be held while worker is alive"
    );
    std::fs::write(&release, b"go").unwrap();
    handle.join().unwrap();

    // After worker exit: ZERO sidecar files linger in data/flow/owner/repo!
    let repo_dir = data.join("flow/owner/repo");
    let entries: Vec<String> = std::fs::read_dir(&repo_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    for ext in [
        "job", "answer", "cancel", "wait", "log", "running", "waiting",
    ] {
        assert!(
            !entries.iter().any(|n| n.ends_with(&format!(".{ext}"))),
            "sidecar .{ext} must not linger: {entries:?}"
        );
    }

    // Completion is in flow.db; also verify cap_log_tail directly for >64 KiB input.
    let capped =
        store::jobs::cap_log_tail(format!("{}TAIL-MARKER\n", "A".repeat(80_000)).as_bytes());
    assert!(capped.len() <= LOG_TAIL_MAX);
    assert!(capped.ends_with("TAIL-MARKER\n"));

    drop(queue);
    let db = FlowDb::open(data).unwrap();
    let detail = db.show_job("owner/repo#3-1").unwrap();
    assert_eq!(detail.summary.state, "done", "answer={:?}", detail.answer);
    assert!(detail.answer.is_some());
    assert!(!detail.alive);
}

/// Symlinked `data/flow`, `data/flow/<owner>`, `data/flow/<owner>/<repo>`, or
/// legacy flow files must be refused loudly by discovery/import (`Queue::open`),
/// `Data::open`, mutation guards (`cn flow db`), and `export-legacy` (both
/// normal and `--force`), while legitimate non-legacy files remain ignored.
#[test]
fn symlinked_legacy_flow_dirs_and_files_are_refused_loudly() {
    use crate::events::store::Why;
    let why = Why::new("operator (uid 1)", "symlink check").unwrap();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();

    for kind in ["flow_dir", "owner_dir", "repo_dir", "legacy_file"] {
        // 1. Fresh open (`Queue::open` and `Data::open`) must refuse without following.
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let target_dir = dir.path().join("external");
        std::fs::create_dir_all(&target_dir).unwrap();
        let rec_bytes = serde_json::to_vec(&crate::flow::Record::default()).unwrap();
        match kind {
            "flow_dir" => {
                std::fs::create_dir_all(target_dir.join("owner/repo")).unwrap();
                std::fs::write(target_dir.join("owner/repo/3.json"), &rec_bytes).unwrap();
                std::os::unix::fs::symlink(&target_dir, data.join("flow")).unwrap();
            }
            "owner_dir" => {
                std::fs::create_dir_all(data.join("flow")).unwrap();
                std::fs::create_dir_all(target_dir.join("repo")).unwrap();
                std::fs::write(target_dir.join("repo/3.json"), &rec_bytes).unwrap();
                std::os::unix::fs::symlink(&target_dir, data.join("flow/owner")).unwrap();
            }
            "repo_dir" => {
                std::fs::create_dir_all(data.join("flow/owner")).unwrap();
                std::fs::write(target_dir.join("3.json"), &rec_bytes).unwrap();
                std::os::unix::fs::symlink(&target_dir, data.join("flow/owner/repo")).unwrap();
            }
            "legacy_file" => {
                std::fs::create_dir_all(data.join("flow/owner/repo")).unwrap();
                let target_file = target_dir.join("3.json");
                std::fs::write(&target_file, &rec_bytes).unwrap();
                std::os::unix::fs::symlink(&target_file, data.join("flow/owner/repo/3.json"))
                    .unwrap();
            }
            _ => unreachable!(),
        }

        let err = Queue::open(&data)
            .err()
            .unwrap_or_else(|| panic!("{kind}: Queue::open must refuse symlink"));
        let msg = err.to_string();
        assert!(
            msg.contains("symlink") || msg.contains("regular file"),
            "{kind}: expected symlink/regular-file refusal, got: {msg}"
        );
        if kind != "legacy_file" {
            let err = Data::open(&data, &repo)
                .err()
                .unwrap_or_else(|| panic!("{kind}: Data::open must refuse symlinked dir"));
            assert!(
                err.to_string().contains("symlink"),
                "{kind}: Data::open expected symlink refusal, got: {err}"
            );
            assert!(
                !target_dir.join("lock").exists() && !target_dir.join("repo/lock").exists(),
                "{kind}: Data::open must not create lock in symlink target"
            );
        }

        // 2. Existing flow.db: mutation guard and export-legacy (with and without --force)
        //    must all refuse loudly once a symlink is present.
        let dir2 = tempfile::tempdir().unwrap();
        let data2 = dir2.path().join("data");
        {
            let _q = Queue::open(&data2).unwrap();
        }
        let target2 = dir2.path().join("external");
        std::fs::create_dir_all(&target2).unwrap();
        match kind {
            "flow_dir" => {
                let _ = std::fs::remove_dir_all(data2.join("flow"));
                std::os::unix::fs::symlink(&target2, data2.join("flow")).unwrap();
            }
            "owner_dir" => {
                std::fs::create_dir_all(data2.join("flow")).unwrap();
                std::os::unix::fs::symlink(&target2, data2.join("flow/owner")).unwrap();
            }
            "repo_dir" => {
                std::fs::create_dir_all(data2.join("flow/owner")).unwrap();
                std::os::unix::fs::symlink(&target2, data2.join("flow/owner/repo")).unwrap();
            }
            "legacy_file" => {
                std::fs::create_dir_all(data2.join("flow/owner/repo")).unwrap();
                let target_file = target2.join("3.json");
                std::fs::write(&target_file, &rec_bytes).unwrap();
                std::os::unix::fs::symlink(&target_file, data2.join("flow/owner/repo/3.json"))
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let mut db = FlowDb::open(&data2).unwrap();
        assert!(
            db.prune_records(14, &why).unwrap_err().refused(),
            "{kind}: mutation guard must refuse symlink"
        );
        assert!(
            db.export_legacy(false, &why).unwrap_err().refused(),
            "{kind}: export-legacy must refuse symlink"
        );
        assert!(
            db.export_legacy(true, &why).unwrap_err().refused(),
            "{kind}: export-legacy --force must refuse symlink"
        );
    }

    // Legitimate non-legacy files (pause, machine.pause, nudge, migrated, running) stay fine.
    let ok_dir = tempfile::tempdir().unwrap();
    let ok_data = ok_dir.path();
    let ok_repo_dir = ok_data.join("flow/owner/repo");
    std::fs::create_dir_all(&ok_repo_dir).unwrap();
    std::fs::write(ok_data.join("flow/machine.pause"), b"{}").unwrap();
    std::fs::write(ok_data.join("flow").join(store::NUDGE), b"").unwrap();
    std::fs::write(ok_repo_dir.join("pause"), b"{}").unwrap();
    std::fs::write(ok_repo_dir.join("3.json.migrated"), b"{}").unwrap();
    std::fs::write(ok_repo_dir.join("3-1.running"), b"").unwrap();
    let _q = Queue::open(ok_data).unwrap();
}

/// If `conaryd` restarts (`jobs::watch`) while a DB-backed worker is waiting
/// for a machine slot (`waiting_since = Some(...)`) and that worker then exits
/// without writing an answer:
/// - `watch()` clears `waiting_since` in `flow.db` and preserves the unlocked
///   `.running` exit signal while `answer_json IS NULL`,
/// - `jobs::wait` / `jobs::wake_deadline` immediately drop the stale wait and
///   target `work.deadline` rather than `wait_cap`, and
/// - `jobs::completion` (`collect_db`) immediately detects the lost worker at
///   `work.deadline` (not `wait_cap`), records the terminal timeout in
///   `flow.db`, and reaps `.running` so zero files linger afterward.
#[test]
fn watched_worker_exiting_without_answer_preserves_exit_signal_and_clears_wait() {
    use std::sync::{Arc, Condvar, Mutex};

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let started = 10_000u64;
    let deadline = started + 1_200;
    let wait_cap = 10_800u64;

    {
        let _q = Queue::open(data).unwrap();
    }
    let ds = Data::open(data, &repo).unwrap();
    let job_path = ds.job_path(3, 1);
    let mut rec = sample_record(3, 1, job_path.clone(), started);
    rec.jobs[0].purpose = jobs::Purpose::Proof;
    rec.jobs[0].deadline = deadline;
    rec.jobs[0].wait_cap = Some(wait_cap);
    let work = rec.jobs[0].clone();
    save_work(
        &ds,
        "owner/repo",
        3,
        &rec,
        &work,
        &sample_invocation(deadline),
    );
    drop(ds);

    // Worker enters a machine-slot wait while holding its `.running` flock.
    jobs::test_db::write_wait(
        &job_path,
        &jobs::Wait {
            waited: 0,
            waiting_since: Some(started),
        },
    );
    let running_path = job_path.with_extension("running");
    let worker_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&running_path)
        .unwrap();
    worker_lock.try_lock().unwrap();

    // Simulate a restarted `conaryd` watching the inherited worker via `jobs::watch`.
    let notified = Arc::new((Mutex::new(false), Condvar::new()));
    let notified_cb = Arc::clone(&notified);
    jobs::watch(
        &job_path,
        Arc::new(move || {
            let (lock, cvar) = &*notified_cb;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }),
    )
    .unwrap();

    // Worker exits abruptly without writing an answer (releases flock).
    let _ = worker_lock.unlock();
    drop(worker_lock);

    // Wait for `jobs::watch` to observe exit and fire `ended`.
    let (lock, cvar) = &*notified;
    let mut done = lock.lock().unwrap();
    while !*done {
        let (guard, timeout) = cvar
            .wait_timeout(done, std::time::Duration::from_secs(5))
            .unwrap();
        assert!(!timeout.timed_out(), "jobs::watch never notified on exit");
        done = guard;
    }

    // Wait state is cleared immediately, wake targets `deadline` (not `wait_cap`),
    // and `.running` is not removed before `flow.db` records a terminal answer.
    let db = FlowDb::open(data).unwrap();
    let mid = db.show_job("owner/repo#3-1").unwrap();
    assert_eq!(
        mid.summary.waiting_since, None,
        "watch must clear stale waiting_since on exit without answer"
    );
    assert!(
        running_path.exists(),
        ".running exit signal must stay until flow.db records terminal state"
    );
    assert_eq!(jobs::wait(&work).unwrap().waiting_since, None);
    assert_eq!(jobs::wake_deadline(&work), deadline);

    // `collect_db` (`jobs::completion`) at `deadline` (far before `started + wait_cap`)
    // immediately detects the lost worker, records timeout in flow.db, and reaps `.running`.
    let cut = jobs::completion(&work, deadline).unwrap();
    assert!(
        matches!(cut.result, Some(Err(_))),
        "lost worker must time out at deadline, not wait for wait_cap: {cut:?}"
    );
    assert_eq!(cut.at, deadline);
    assert!(
        !running_path.exists(),
        ".running must be removed once collect_db reaps the lost worker"
    );
    let after = db.show_job("owner/repo#3-1").unwrap();
    assert_eq!(after.summary.state, "timed_out");
    assert_eq!(after.summary.waiting_since, None);
}

/// If a DB-backed worker exits without writing an answer (leaving an unlocked
/// `.running` file), `jobs::completion` (`collect_db`) immediately detects the
/// lost worker even before `work.deadline`, records the timeout in `flow.db`,
/// and reaps `.running`.
#[test]
fn lost_worker_is_detected_and_reaped_before_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let started = 10_000u64;
    let deadline = started + 10_800;

    {
        let _q = Queue::open(data).unwrap();
    }
    let ds = Data::open(data, &repo).unwrap();
    let job_path = ds.job_path(3, 1);
    let mut rec = sample_record(3, 1, job_path.clone(), started);
    rec.jobs[0].purpose = jobs::Purpose::Prepare;
    rec.jobs[0].deadline = deadline;
    rec.jobs[0].wait_cap = Some(10_800);
    let work = rec.jobs[0].clone();
    save_work(
        &ds,
        "owner/repo",
        3,
        &rec,
        &work,
        &sample_invocation(deadline),
    );
    drop(ds);

    let running_path = job_path.with_extension("running");
    std::fs::write(&running_path, b"").unwrap();

    let now = started + 100;
    let cut = jobs::completion(&work, now).unwrap();
    assert!(
        matches!(cut.result, Some(Err(_))),
        "lost worker must be detected immediately before deadline: {cut:?}"
    );
    assert_eq!(cut.at, now);
    assert!(
        !running_path.exists(),
        ".running must be removed once collect_db reaps the lost worker"
    );
    let db = FlowDb::open(data).unwrap();
    let after = db.show_job("owner/repo#3-1").unwrap();
    assert_eq!(after.summary.state, "timed_out");
    assert_eq!(after.summary.ended_at, Some(now));
}

/// Corrupt or uncleaned closed PR records fail closed across `delete_record`,
/// `reopen_record`, `delete_job`, `prune_records`, `prune_jobs`, and automatic
/// retention pruning (`Queue::upkeep_at`), so neither manual nor automatic
/// cleanup can drop records with live permissions or unreadable state.
#[test]
fn delete_and_prune_fail_closed_on_corrupt_and_uncleaned_records() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let queue = Queue::open(data).unwrap();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let ds = Data::open(data, &repo).unwrap();
    let now = 20_000_000u64;
    let old = now - RETENTION - 10;

    // PR 1: closed >14d ago, granted live permission, finished job >14d ago.
    let j1 = ds.job_path(1, 1);
    let mut r1 = sample_record(1, 1, j1.clone(), old);
    r1.live.insert(flow::Grant::new(head(1), flow::SETTLED));
    save_work(
        &ds,
        "owner/repo",
        1,
        &r1,
        &r1.jobs[0],
        &sample_invocation(old + 100),
    );
    // PR 2: closed >14d ago, corrupt record_json, finished job >14d ago.
    let j2 = ds.job_path(2, 1);
    let r2 = sample_record(2, 1, j2.clone(), old);
    save_work(
        &ds,
        "owner/repo",
        2,
        &r2,
        &r2.jobs[0],
        &sample_invocation(old + 100),
    );
    // PR 3: closed >14d ago, clean Record, finished job >14d ago -> prunable.
    let j3 = ds.job_path(3, 1);
    let r3 = sample_record(3, 1, j3.clone(), old);
    save_work(
        &ds,
        "owner/repo",
        3,
        &r3,
        &r3.jobs[0],
        &sample_invocation(old + 100),
    );
    // PR 4: closed >14d ago, pending cleanup remaining.
    let mut r4 = flow::Record::default();
    r4.cleanup.insert(flow::Grant::new(head(4), flow::SETTLED));
    ds.save(4, &r4).unwrap();
    // PR 5: closed >14d ago, landing intent still recorded.
    let r5 = flow::Record {
        landing: Some(flow::Landing {
            permission: None,
            head: head(5),
            target: "main".into(),
            revision: None,
            base: head(1),
            accepted: false,
            retry: false,
        }),
        ..Default::default()
    };
    ds.save(5, &r5).unwrap();
    drop(ds);

    jobs::test_db::write_answer(&j1, &sample_completion(old, 0));
    jobs::test_db::write_answer(&j2, &sample_completion(old, 0));
    jobs::test_db::write_answer(&j3, &sample_completion(old, 0));

    {
        let conn = Connection::open(store::path(data)).unwrap();
        conn.execute(
            "UPDATE pr_records SET open = 0, closed_at = ?1 WHERE pr IN (1, 2, 3, 4, 5)",
            rusqlite::params![old as i64],
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_records SET record_json = '{corrupt' WHERE pr = 2",
            [],
        )
        .unwrap();
    }

    // Automatic retention pruning prunes ONLY clean PR 3 and its job 3-1.
    queue.upkeep_at(now);
    drop(queue);

    let mut db = FlowDb::open(data).unwrap();
    let why = store::Why::new("operator", "test").unwrap();
    let prs: Vec<u64> = db
        .list_records(Some("owner/repo"), true)
        .unwrap()
        .into_iter()
        .map(|r| r.pr)
        .collect();
    assert_eq!(
        prs,
        vec![1, 2, 4, 5],
        "only clean closed PR 3 may be pruned"
    );
    let mut job_ids: Vec<String> = db
        .list_jobs(Some("owner/repo"), None, None)
        .unwrap()
        .into_iter()
        .map(|j| j.job_id)
        .collect();
    job_ids.sort();
    assert_eq!(
        job_ids,
        vec!["owner/repo#1-1", "owner/repo#2-1"],
        "jobs for uncleaned/corrupt PR records must not be pruned"
    );

    // Closed uncleaned PRs (open = 0) are refused by delete_record and delete_job.
    assert!(
        db.delete_record("owner/repo", 1, &why)
            .unwrap_err()
            .to_string()
            .contains("live")
    );
    assert!(
        db.delete_record("owner/repo", 4, &why)
            .unwrap_err()
            .to_string()
            .contains("cleanup")
    );
    assert!(
        db.delete_record("owner/repo", 5, &why)
            .unwrap_err()
            .to_string()
            .contains("landing")
    );
    assert!(
        db.delete_job("owner/repo#1-1", &why)
            .unwrap_err()
            .to_string()
            .contains("live")
    );
    // Corrupt closed record fails closed on delete_record, reopen_record, and delete_job.
    assert!(
        db.delete_record("owner/repo", 2, &why)
            .unwrap_err()
            .refused()
    );
    assert!(
        db.reopen_record("owner/repo", 2, &why)
            .unwrap_err()
            .refused()
    );
    assert!(db.delete_job("owner/repo#2-1", &why).unwrap_err().refused());
    // Manual prune also keeps PRs 1, 2, 4, 5 and their jobs.
    assert_eq!(db.prune_records(0, &why).unwrap(), 0);
    assert_eq!(db.prune_jobs(0, &why).unwrap(), 0);
}

/// When a DB-backed worker fails before committing an answer (e.g., unreadable
/// `request_json`) with no launcher reaper, it still persists its error message
/// into `jobs.log_tail` while leaving `.running` unlocked as the exit signal.
#[test]
fn worker_error_without_answer_persists_log_tail() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let queue = Queue::open(data).unwrap();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let ds = Data::open(data, &repo).unwrap();
    let now = jobs::now();
    let job_path = ds.job_path(7, 1);
    let rec = sample_record(7, 1, job_path.clone(), now);
    save_work(
        &ds,
        "owner/repo",
        7,
        &rec,
        &rec.jobs[0],
        &sample_invocation(now + 60),
    );
    drop(ds);

    {
        let conn = Connection::open(store::path(data)).unwrap();
        conn.execute(
            "UPDATE jobs SET request_json = '{}' WHERE pr = 7 AND seq = 1",
            [],
        )
        .unwrap();
    }

    assert!(jobs::worker(&job_path).is_err());
    drop(queue);

    let db = FlowDb::open(data).unwrap();
    let detail = db.show_job("owner/repo#7-1").unwrap();
    assert!(detail.answer.is_none());
    let tail = detail
        .log_tail
        .as_deref()
        .expect("worker error must be persisted to jobs.log_tail");
    assert!(
        !tail.trim().is_empty(),
        "log_tail must contain worker error details"
    );
}

/// `reopen_record` and `cancel_job` both mark the affected repo pending in
/// `mailbox_repos` inside their transaction before nudging `conaryd`, so an
/// idle `Queue::take` picks the repo up immediately instead of going back to
/// sleep.
#[test]
fn reopen_record_and_cancel_job_queue_repo_for_idle_take() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let queue = Queue::open(data).unwrap();
    let now = jobs::now();

    let repo_a: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let ds_a = Data::open(data, &repo_a).unwrap();
    ds_a.save(4, &flow::Record::default()).unwrap();
    drop(ds_a);

    let repo_b: conary_core::op::Repo = "owner/other".parse().unwrap();
    let ds_b = Data::open(data, &repo_b).unwrap();
    let j5 = ds_b.job_path(5, 1);
    let r5 = sample_record(5, 1, j5, now);
    save_work(
        &ds_b,
        "owner/other",
        5,
        &r5,
        &r5.jobs[0],
        &sample_invocation(now + 60),
    );
    drop(ds_b);

    {
        let conn = Connection::open(store::path(data)).unwrap();
        conn.execute(
            "UPDATE pr_records SET open = 0, closed_at = ?1 WHERE repo = 'owner/repo' AND pr = 4",
            rusqlite::params![now as i64],
        )
        .unwrap();
    }

    // Mailbox is completely idle before admin mutations.
    assert!(queue.take(now).unwrap().is_none());

    let mut db = FlowDb::open(data).unwrap();
    let why = store::Why::new("operator", "recheck").unwrap();
    db.reopen_record("owner/repo", 4, &why).unwrap();

    let work_a = queue
        .take(now)
        .unwrap()
        .expect("idle Queue::take must pick up reopened repo immediately");
    assert_eq!(work_a.repo, "owner/repo");
    queue.finish(&work_a, &[], now).unwrap();
    assert!(queue.take(now).unwrap().is_none());

    db.cancel_job("owner/other#5-1", &why).unwrap();
    let work_b = queue
        .take(now)
        .unwrap()
        .expect("idle Queue::take must pick up repo with cancelled job immediately");
    assert_eq!(work_b.repo, "owner/other");
    queue.finish(&work_b, &[], now).unwrap();
}
