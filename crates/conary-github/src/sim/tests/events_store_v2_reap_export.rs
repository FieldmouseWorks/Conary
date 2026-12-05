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
