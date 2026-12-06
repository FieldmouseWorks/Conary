//! Regression tests for:
//! - reaping stale unlocked `.running` files on retention prune and admin delete,
//! - lossless `jobs.log_tail` export (`<stem>.log`) and re-import round-trips
//!   (both normal and `--force`).
use super::events_store_v2::{sample_completion, sample_invocation, sample_record, save_work};
use crate::events::Queue;
use crate::events::store::{self, FlowDb, LOG_TAIL_MAX, RETENTION, Why};
use crate::flow::{Data, jobs};
use rusqlite::Connection;

#[test]
fn prune_and_delete_reap_stale_unlocked_running_files() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let queue = Queue::open(data).unwrap();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let ds = Data::open(data, &repo).unwrap();
    let now = 20_000_000u64;
    let old = now - RETENTION - 10;

    // Seed 4 closed >14d clean PRs with finished >14d jobs, each with a stale unlocked `.running`.
    let mut job_paths = Vec::new();
    for pr in 1..=4u64 {
        let jp = ds.job_path(pr, 1);
        let rec = sample_record(pr, 1, jp.clone(), old);
        save_work(
            &ds,
            "owner/repo",
            pr,
            &rec,
            &rec.jobs[0],
            &sample_invocation(old + 100),
        );
        job_paths.push(jp);
    }
    drop(ds);

    for jp in &job_paths {
        jobs::test_db::write_answer(jp, &sample_completion(old, 0));
        std::fs::write(jp.with_extension("running"), b"").unwrap();
    }
    {
        let conn = Connection::open(store::path(data)).unwrap();
        conn.execute(
            "UPDATE pr_records SET open = 0, closed_at = ?1 WHERE pr IN (1, 2, 3, 4)",
            rusqlite::params![old as i64],
        )
        .unwrap();
    }

    let why = Why::new("operator", "reap stale").unwrap();
    let mut db = FlowDb::open(data).unwrap();

    // 1. `delete_job` on finished job 1-1 reaps its stale unlocked `.running`.
    db.delete_job("owner/repo#1-1", &why).unwrap();
    assert!(
        !job_paths[0].with_extension("running").exists(),
        "delete_job must reap stale unlocked .running"
    );

    // 2. `delete_record` on clean closed PR 2 reaps stale unlocked `.running` for 2-1.
    db.delete_record("owner/repo", 2, &why).unwrap();
    assert!(
        !job_paths[1].with_extension("running").exists(),
        "delete_record must reap stale unlocked .running"
    );

    // 3. Keep 4-1's `.running` actively locked so retention must skip PR 4 / 4-1,
    //    while pruning PR 3 and job 3-1 and reaping 3-1's stale unlocked `.running`.
    let lock_path = job_paths[3].with_extension("running");
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    held.try_lock().unwrap();
    drop(db);

    queue.upkeep_at(now);
    drop(queue);

    assert!(
        !job_paths[2].with_extension("running").exists(),
        "retention prune must reap stale unlocked .running for pruned job 3-1"
    );
    assert!(
        lock_path.exists(),
        "locked .running for live worker 4-1 must not be removed"
    );
    let _ = held.unlock();
    drop(held);

    // Once unlocked, manual prune_records / prune_jobs also reap 4-1's `.running`.
    let mut db = FlowDb::open(data).unwrap();
    assert_eq!(db.prune_records(0, &why).unwrap(), 1);
    assert_eq!(db.prune_jobs(0, &why).unwrap(), 1);
    assert!(
        !lock_path.exists(),
        "manual prune must reap stale unlocked .running"
    );
}

#[test]
fn export_legacy_round_trips_job_log_tail_losslessly_including_force() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let queue = Queue::open(data).unwrap();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let ds = Data::open(data, &repo).unwrap();
    let now = jobs::now();

    let j1 = ds.job_path(3, 1);
    let mut r1 = sample_record(3, 1, j1.clone(), now);
    let j2 = ds.job_path(3, 2);
    let mut w2 = r1.jobs[0].clone();
    w2.job.id = "3-2".into();
    w2.path = j2.clone();
    r1.jobs.push(w2);
    r1.sequence = 2;
    save_work(
        &ds,
        "owner/repo",
        3,
        &r1,
        &r1.jobs[0],
        &sample_invocation(now + 60),
    );
    save_work(
        &ds,
        "owner/repo",
        3,
        &r1,
        &r1.jobs[1],
        &sample_invocation(now + 60),
    );
    drop(ds);
    drop(queue);

    // Exact 64 KiB log tail without trailing newline on 3-1, and short tail on 3-2.
    let exact_cap = format!("{}EXACT-TAIL-NO-NL", "X".repeat(LOG_TAIL_MAX - 16));
    assert_eq!(exact_cap.len(), LOG_TAIL_MAX);
    let tail_2 = "line-one\nline-two\n";
    {
        let conn = Connection::open(store::path(data)).unwrap();
        conn.execute(
            "UPDATE jobs SET log_tail = ?1 WHERE repo = 'owner/repo' AND pr = 3 AND seq = 1",
            rusqlite::params![&exact_cap],
        )
        .unwrap();
        conn.execute(
            "UPDATE jobs SET log_tail = ?1 WHERE repo = 'owner/repo' AND pr = 3 AND seq = 2",
            rusqlite::params![tail_2],
        )
        .unwrap();
    }

    let why = Why::new("operator", "export log tail").unwrap();
    let mut db = FlowDb::open(data).unwrap();
    db.export_legacy(false, &why).unwrap();

    let repo_dir = data.join("flow/owner/repo");
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("3-1.log")).unwrap(),
        exact_cap,
        "3-1.log must match log_tail byte-for-byte"
    );
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("3-2.log")).unwrap(),
        tail_2,
        "3-2.log must match log_tail byte-for-byte"
    );

    // Round-trip into a fresh directory via legacy import.
    let fresh = tempfile::tempdir().unwrap();
    let dst = fresh.path();
    std::fs::copy(data.join("events.json"), dst.join("events.json")).unwrap();
    std::fs::copy(data.join("deliveries.json"), dst.join("deliveries.json")).unwrap();
    let dst_repo = dst.join("flow/owner/repo");
    std::fs::create_dir_all(&dst_repo).unwrap();
    for entry in std::fs::read_dir(&repo_dir).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), dst_repo.join(entry.file_name())).unwrap();
    }
    let _q = Queue::open(dst).unwrap();
    let fresh_db = FlowDb::open(dst).unwrap();
    assert_eq!(
        fresh_db
            .show_job("owner/repo#3-1")
            .unwrap()
            .log_tail
            .as_deref(),
        Some(exact_cap.as_str())
    );
    assert_eq!(
        fresh_db
            .show_job("owner/repo#3-2")
            .unwrap()
            .log_tail
            .as_deref(),
        Some(tail_2)
    );

    // Under `--force`, updating 3-1's log_tail and clearing 3-2's removes stale 3-2.log.
    {
        let conn = Connection::open(store::path(data)).unwrap();
        conn.execute(
            "UPDATE jobs SET log_tail = 'updated-tail' WHERE repo = 'owner/repo' AND pr = 3 AND seq = 1",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE jobs SET log_tail = NULL WHERE repo = 'owner/repo' AND pr = 3 AND seq = 2",
            [],
        )
        .unwrap();
    }
    db.export_legacy(true, &why).unwrap();
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("3-1.log")).unwrap(),
        "updated-tail"
    );
    assert!(
        !repo_dir.join("3-2.log").exists(),
        "stale 3-2.log must be removed under --force when log_tail is cleared"
    );
}

#[test]
fn interrupted_export_marker_refuses_import_and_mutations_until_forced_export_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let queue = Queue::open(data).unwrap();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let ds = Data::open(data, &repo).unwrap();
    let now = jobs::now();
    let jp = ds.job_path(3, 1);
    let rec = sample_record(3, 1, jp.clone(), now);
    save_work(
        &ds,
        "owner/repo",
        3,
        &rec,
        &rec.jobs[0],
        &sample_invocation(now + 60),
    );
    drop(ds);
    drop(queue);

    // Simulate a crashed mid-write `export-legacy --force`: partial legacy file
    // on disk alongside `<data>/flow/.exporting`.
    let repo_dir = data.join("flow/owner/repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(repo_dir.join("open"), r#"{"at":1,"prs":[99]}"#).unwrap();
    let marker = data.join("flow/.exporting");
    std::fs::write(&marker, b"exporting\n").unwrap();

    // 1. `Queue::open` (import) must refuse loudly rather than importing mixed state.
    let err = Queue::open(data)
        .err()
        .expect("import must refuse .exporting");
    assert!(
        err.to_string().contains(".exporting"),
        "expected .exporting refusal, got: {err}"
    );
    assert!(
        marker.exists(),
        ".exporting marker must remain after refused import"
    );

    // 2. `cn flow db` mutations and plain `export-legacy` (without --force) must refuse.
    let why = Why::new("operator", "test").unwrap();
    let mut db = FlowDb::open(data).unwrap();
    assert!(
        db.prune_records(14, &why).unwrap_err().refused(),
        "flow mutations must refuse while .exporting exists"
    );
    assert!(
        db.clear_deliveries(&why).unwrap_err().refused(),
        "delivery mutations must refuse while .exporting exists"
    );
    assert!(
        db.export_legacy(false, &why).unwrap_err().refused(),
        "plain export-legacy must refuse while .exporting exists"
    );

    // 3. Re-running `export-legacy --force` recovers cleanly and clears `.exporting`.
    db.export_legacy(true, &why).unwrap();
    assert!(
        !marker.exists(),
        "successful export-legacy --force must remove .exporting"
    );
    drop(db);

    // 4. Subsequent `Queue::open` succeeds cleanly with PR #3 intact and no resurrected PR #99.
    let _q = Queue::open(data).unwrap();
    let db = FlowDb::open(data).unwrap();
    let prs: Vec<u64> = db
        .list_records(Some("owner/repo"), true)
        .unwrap()
        .into_iter()
        .map(|r| r.pr)
        .collect();
    assert_eq!(prs, vec![3]);
}

#[test]
fn delete_job_and_prune_jobs_never_leave_dangling_work_on_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let queue = Queue::open(data).unwrap();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let ds = Data::open(data, &repo).unwrap();
    let now = 20_000_000u64;
    let old_job = now - RETENTION - 10;
    let recent_close = now - 5 * 86_400;

    for pr in [10u64, 11] {
        let jp = ds.job_path(pr, 1);
        let rec = sample_record(pr, 1, jp.clone(), old_job);
        save_work(
            &ds,
            "owner/repo",
            pr,
            &rec,
            &rec.jobs[0],
            &sample_invocation(old_job + 60),
        );
        jobs::test_db::write_answer(&jp, &sample_completion(old_job, 0));
    }
    drop(ds);
    drop(queue);

    {
        let conn = Connection::open(store::path(data)).unwrap();
        conn.execute(
            "UPDATE pr_records SET open = 0, closed_at = ?1 WHERE pr IN (10, 11)",
            rusqlite::params![recent_close as i64],
        )
        .unwrap();
    }

    let why = Why::new("operator", "cleanup").unwrap();
    let mut db = FlowDb::open(data).unwrap();

    // 1. `prune_jobs` must NOT prune jobs still referenced by retained PR records.
    assert_eq!(
        db.prune_jobs(14, &why).unwrap(),
        0,
        "prune_jobs must skip jobs still referenced by existing pr_records"
    );
    assert!(db.show_job("owner/repo#10-1").is_ok());
    assert!(db.show_job("owner/repo#11-1").is_ok());

    // 2. `delete_job` removes the matching `Work` entry from PR #10's `Record.jobs`.
    db.delete_job("owner/repo#10-1", &why).unwrap();
    assert!(db.show_job("owner/repo#10-1").unwrap_err().refused());

    // 3. Reopening PR #10 leaves zero dangling `Work` entries for `observe::hydrate`.
    db.reopen_record("owner/repo", 10, &why).unwrap();
    let detail = db.show_record("owner/repo", 10).unwrap();
    let record: crate::flow::Record = serde_json::from_value(detail.record).unwrap();
    assert!(
        record.jobs.is_empty(),
        "deleted job 10-1 must be removed from PR #10's Record.jobs: {:?}",
        record.jobs
    );
}

#[test]
fn late_worker_answer_past_deadline_persists_timeout_in_flow_db_and_status() {
    use conary_core::plugin::{Answer, CONTRACT, Context, Executed, FixResult, Identity, Response};

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let queue = Queue::open(data).unwrap();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let ds = Data::open(data, &repo).unwrap();
    let started = 400u64;
    let jp = ds.job_path(3, 1);
    let rec = sample_record(3, 1, jp.clone(), started);
    // `sample_record` sets deadline = started + 600 = 1000, wait_cap = Some(1600).
    let work = rec.jobs[0].clone();
    save_work(
        &ds,
        "owner/repo",
        3,
        &rec,
        &work,
        &sample_invocation(work.deadline),
    );
    drop(ds);
    drop(queue);

    // Worker persists a late successful `done` completion past effective deadline (1000 + 10 = 1010).
    let late_resp = Response {
        contract: CONTRACT.into(),
        by: Identity {
            engine: "fixture".into(),
            session: Some("s1".into()),
        },
        execution: Some(Executed {
            model: None,
            effort: None,
            context: Context::Fresh,
        }),
        answer: Answer::Fix {
            result: FixResult::Unable {
                why: "late fixture".into(),
            },
            answers: Some(Vec::new()),
        },
    };
    let late_completion = jobs::Completion {
        at: 1050,
        waited: 10,
        result: Some(Ok(late_resp)),
    };
    jobs::test_db::write_answer(&jp, &late_completion);

    let db = FlowDb::open(data).unwrap();
    let before = db.show_job("owner/repo#3-1").unwrap();
    assert_eq!(before.summary.state, "done");
    assert_eq!(before.summary.ended_at, Some(1050));

    // Flow collects the completion at now = 1060: late answer is overridden as timed_out.
    let cut = jobs::completion(&work, 1060).unwrap();
    assert_eq!(cut.at, 1010);
    assert_eq!(cut.waited, 10);
    assert!(
        matches!(cut.result, Some(Err(_))),
        "expected timeout: {cut:?}"
    );

    // `cn flow db jobs show` must agree with the timeout consumed by the flow.
    let after = db.show_job("owner/repo#3-1").unwrap();
    assert_eq!(
        after.summary.state, "timed_out",
        "late-answer timeout must be persisted to jobs.state"
    );
    assert_eq!(after.summary.ended_at, Some(1010));
    assert_eq!(after.summary.cancel_reason.as_deref(), Some("deadline"));
    let stored: jobs::Completion = serde_json::from_value(after.answer.unwrap()).unwrap();
    assert_eq!(stored.at, 1010);
    assert!(matches!(stored.result, Some(Err(_))));

    // `cn flow status` must also report `timed_out`, never `done`.
    let report = store::status::inspect(&store::status::Query {
        data,
        repo: &repo,
        pr: Some(3),
        config: None,
        index_dir: &data.join("no-index"),
        socket: None,
        now: 1060,
    })
    .unwrap();
    let status_job = &report.details[0].jobs[0];
    assert_eq!(status_job.job_id, "owner/repo#3-1");
    assert_eq!(status_job.state, "timed_out");
    assert_eq!(status_job.ended_at, Some(1010));

    // Re-collecting is idempotent and does not bump `updated_at`.
    let updated_before = after.summary.updated_at;
    let cut2 = jobs::completion(&work, 1090).unwrap();
    assert_eq!(cut2.at, 1010);
    let after2 = db.show_job("owner/repo#3-1").unwrap();
    assert_eq!(after2.summary.state, "timed_out");
    assert_eq!(after2.summary.updated_at, updated_before);
}

#[test]
fn status_deadline_countdown_includes_in_progress_slot_wait_and_caps_at_wait_cap() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let queue = Queue::open(data).unwrap();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let ds = Data::open(data, &repo).unwrap();
    let started = 400u64;
    let jp = ds.job_path(3, 1);
    let mut rec = sample_record(3, 1, jp.clone(), started);
    // deadline = 1000, wait_cap = 600s.
    rec.jobs[0].deadline = 1000;
    rec.jobs[0].wait_cap = Some(600);
    let work = rec.jobs[0].clone();
    let mut inv = sample_invocation(work.deadline);
    inv.wait_cap = work.wait_cap;
    save_work(&ds, "owner/repo", 3, &rec, &work, &inv);
    drop(ds);
    drop(queue);

    // Worker has 50s completed wait and is currently waiting since t = 980.
    // `runs_out`: 980 + (600 - 50) + WAIT_ROUNDING(2) = 1532.
    jobs::test_db::write_wait(
        &jp,
        &jobs::Wait {
            waited: 50,
            waiting_since: Some(980),
        },
    );
    let expected_runs_out = jobs::wake_deadline(&work);
    assert_eq!(expected_runs_out, 1532);

    // (a) At now = 1100 (past raw deadline 1000 and past 1000 + 50 = 1050, within wait_cap):
    // `cn flow status` must report positive remaining countdown matching `wake_deadline`.
    let mid = store::status::inspect(&store::status::Query {
        data,
        repo: &repo,
        pr: Some(3),
        config: None,
        index_dir: &data.join("no-index"),
        socket: None,
        now: 1100,
    })
    .unwrap();
    let job_mid = &mid.details[0].jobs[0];
    assert_eq!(job_mid.effective_deadline, expected_runs_out);
    assert_eq!(
        job_mid.deadline_in_secs,
        Some(expected_runs_out - 1100),
        "in-progress slot wait must keep deadline countdown positive while within wait_cap"
    );
    assert_eq!(job_mid.waiting_secs, Some(120));
    assert_eq!(job_mid.waited, 170);

    // (b) At now = 1600 (in-progress wait exceeds wait_cap = 600):
    // countdown reaches 0 and waited caps cleanly at wait_cap (600).
    let capped = store::status::inspect(&store::status::Query {
        data,
        repo: &repo,
        pr: Some(3),
        config: None,
        index_dir: &data.join("no-index"),
        socket: None,
        now: 1600,
    })
    .unwrap();
    let job_capped = &capped.details[0].jobs[0];
    assert_eq!(job_capped.effective_deadline, expected_runs_out);
    assert_eq!(job_capped.deadline_in_secs, Some(0));
    assert_eq!(job_capped.waited, 600);

    // (c) If an unlocked `.running` file proves the worker crashed while waiting,
    // the stale wait no longer extends the deadline past `deadline + completed_waited` (1050).
    std::fs::write(jp.with_extension("running"), b"").unwrap();
    let crashed = store::status::inspect(&store::status::Query {
        data,
        repo: &repo,
        pr: Some(3),
        config: None,
        index_dir: &data.join("no-index"),
        socket: None,
        now: 1100,
    })
    .unwrap();
    let job_crashed = &crashed.details[0].jobs[0];
    assert_eq!(job_crashed.effective_deadline, 1050);
    assert_eq!(job_crashed.deadline_in_secs, Some(0));
    assert_eq!(job_crashed.waiting_since, None);
    assert_eq!(job_crashed.waiting_secs, None);
    assert_eq!(job_crashed.waited, 50);
}
