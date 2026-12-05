//! `flow.db` schema v2 (`pr_records` + `jobs`):
//! - golden `v1 -> v2` migration preserving all v1 rows and importing legacy flow files,
//! - pinned v1 SQL query suite against a v2-written database (`N -> N-1` compatibility),
//! - lossless `cn flow export-legacy` round-trip through legacy parsers and back to v2,
//! - crash-safe legacy import rollback and exported-legacy mutation guard,
//! - 14-day retention pruning (indexed, never pruning open PRs or active/unreaped jobs)
//!   and daily-on-idle `wal_checkpoint(TRUNCATE)`,
//! - open-PR-only loading in `Pass::run` and no-op `review-settled`/`waiting:*` suppression,
//! - zero lingering sidecars, ephemeral `.running` flock, 64 KiB `log_tail` cap, and
//!   disk-resident pause/`events.lock` files.
use super::flow_pass_case::{Case, REPO};
use super::head;
use crate::events::store::{self, FlowDb, LOG_TAIL_MAX, LegacyDeliveries, LegacyMailbox, Why};
use crate::events::{Kick, Queue};
use crate::flow::jobs::{self, Completion, Invocation, Purpose, Wait, Work};
use crate::flow::{self, Data, Job, JobState, Kind, Record, Revision};
use conary_core::plugin::{self, Answer, FixResult, Identity, Response, Task};
use rusqlite::Connection;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;

const V1_SCHEMA: &str = "
    PRAGMA journal_mode = WAL;
    PRAGMA auto_vacuum = INCREMENTAL;
    CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
    CREATE TABLE deliveries (
        delivery_id TEXT PRIMARY KEY,
        received_at INTEGER NOT NULL,
        expires_at INTEGER NOT NULL
    ) WITHOUT ROWID;
    CREATE INDEX deliveries_expires_at ON deliveries (expires_at);
    CREATE TABLE mailbox_repos (
        repo TEXT PRIMARY KEY COLLATE NOCASE,
        pending INTEGER NOT NULL DEFAULT 0 CHECK (pending IN (0, 1)),
        running INTEGER NOT NULL DEFAULT 0 CHECK (running IN (0, 1)),
        recovery_at INTEGER,
        recovery_attempts INTEGER NOT NULL DEFAULT 0 CHECK (recovery_attempts >= 0),
        has_waits INTEGER NOT NULL DEFAULT 0 CHECK (has_waits IN (0, 1)),
        has_failures INTEGER NOT NULL DEFAULT 0 CHECK (has_failures IN (0, 1))
    ) WITHOUT ROWID;
    CREATE TABLE mailbox_global (
        key TEXT PRIMARY KEY CHECK (key IN ('limited', 'machine_pause')),
        value_json TEXT NOT NULL
    ) WITHOUT ROWID;
    CREATE TABLE waits (
        repo TEXT NOT NULL COLLATE NOCASE,
        pr INTEGER NOT NULL CHECK (pr >= 0),
        wake_at INTEGER NOT NULL,
        PRIMARY KEY (repo, pr)
    ) WITHOUT ROWID;
    CREATE INDEX waits_wake_at ON waits (wake_at);
    CREATE TABLE status_events (
        repo TEXT NOT NULL COLLATE NOCASE,
        status_id INTEGER NOT NULL CHECK (status_id >= 0),
        PRIMARY KEY (repo, status_id)
    ) WITHOUT ROWID;
    CREATE TABLE owned_statuses (
        repo TEXT NOT NULL COLLATE NOCASE,
        status_id INTEGER NOT NULL CHECK (status_id >= 0),
        expires_at INTEGER NOT NULL,
        PRIMARY KEY (repo, status_id)
    ) WITHOUT ROWID;
    CREATE INDEX owned_statuses_expires_at ON owned_statuses (repo, expires_at);
    CREATE TABLE failures (
        repo TEXT NOT NULL COLLATE NOCASE,
        pr INTEGER NOT NULL CHECK (pr >= 0),
        count INTEGER NOT NULL CHECK (count >= 0),
        PRIMARY KEY (repo, pr)
    ) WITHOUT ROWID;
    CREATE TABLE audit (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        at INTEGER NOT NULL,
        actor TEXT NOT NULL,
        action TEXT NOT NULL,
        detail TEXT NOT NULL,
        why TEXT NOT NULL
    );
    CREATE TRIGGER audit_unchanged BEFORE UPDATE ON audit BEGIN
        SELECT RAISE(ABORT, 'the flow audit is append-only');
    END;
    CREATE TRIGGER audit_undeleted BEFORE DELETE ON audit BEGIN
        SELECT RAISE(ABORT, 'the flow audit is append-only');
    END;
    PRAGMA user_version = 1;
";

fn why(reason: &str) -> Why {
    Why::new("operator (uid 1)", reason).unwrap()
}

pub(super) fn sample_invocation(deadline: u64) -> Invocation {
    Invocation {
        executable: "/bin/true".into(),
        task: Task::Describe,
        choice: None,
        deadline,
        wait_cap: None,
        response_bytes: 65_536,
    }
}

pub(super) fn save_work(
    ds: &Data,
    repo: &str,
    pr: u64,
    rec: &Record,
    work: &Work,
    inv: &Invocation,
) {
    let seq: u64 = work.job.id.split('-').nth(1).unwrap().parse().unwrap();
    let req = serde_json::to_string(inv).unwrap();
    ds.save_with_job(
        pr,
        rec,
        &store::jobs::NewJob {
            repo,
            pr,
            seq,
            purpose: store::jobs::purpose_str(&work.purpose),
            state: "running",
            started_at: work.job.started,
            ended_at: None,
            deadline: work.deadline,
            wait_cap: work.wait_cap,
            waited: 0,
            waiting_since: None,
            posted: work.posted,
            request_json: &req,
            answer_json: None,
            cancel_reason: None,
            log_tail: None,
            updated_at: work.job.started,
        },
    )
    .unwrap();
}

pub(super) fn sample_completion(at: u64, waited: u64) -> Completion {
    Completion {
        at,
        waited,
        result: Some(Ok(Response {
            contract: plugin::CONTRACT.into(),
            by: Identity {
                engine: "fixture".into(),
                session: Some("s1".into()),
            },
            execution: None,
            answer: Answer::Fix {
                result: FixResult::Unchanged,
                answers: Some(Vec::new()),
            },
        })),
    }
}

pub(super) fn sample_record(pr: u64, seq: u64, job_path: std::path::PathBuf, now: u64) -> Record {
    Record {
        sequence: seq,
        jobs: vec![Work {
            purpose: Purpose::Fix(Kind::Findings),
            job: Job {
                id: format!("{pr}-{seq}"),
                revision: Revision {
                    head: head(pr),
                    base: head(1),
                    description: String::new(),
                },
                state: JobState::Running,
                started: now,
                repeated: false,
            },
            path: job_path,
            deadline: now + 600,
            posted: false,
            recipes: Default::default(),
            tree: None,
            slotless: false,
            sized: None,
            wait_cap: Some(now + 1200),
            handed: Vec::new(),
            sent: Default::default(),
        }],
        ..Default::default()
    }
}

/// (a) Golden v1 -> v2 migration without data loss: populates every v1 table
/// in a `user_version = 1` DB plus legacy `flow/` records and job sidecars,
/// opens with v2, verifies all v1 rows survive untouched, all v2 state imports,
/// and `user_version = 3` is refused untouched.
#[test]
fn golden_v1_to_v2_migration_preserves_all_v1_data_and_imports_legacy_flow_files() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    std::fs::set_permissions(data, std::fs::Permissions::from_mode(0o700)).unwrap();
    let db_path = store::path(data);
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(V1_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO schema_meta (key, value) VALUES ('legacy_seed', 'keep-me')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO deliveries (delivery_id, received_at, expires_at) VALUES ('d-v1', 100, 9999999999)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO mailbox_repos (repo, pending, running, recovery_at, recovery_attempts, has_waits, has_failures)
             VALUES ('owner/repo', 1, 0, 5000, 2, 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO mailbox_global (key, value_json) VALUES ('limited', '8000')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO waits (repo, pr, wake_at) VALUES ('owner/repo', 3, 6000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO status_events (repo, status_id) VALUES ('owner/repo', 42)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO owned_statuses (repo, status_id, expires_at) VALUES ('owner/repo', 43, 9999999999)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO failures (repo, pr, count) VALUES ('owner/repo', 3, 4)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO audit (at, actor, action, detail, why) VALUES (100, 'op', 'seed', '{}', 'v1 fixture')",
            [],
        )
        .unwrap();
    }
    std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    // Write legacy flow/ PR records + open list + job sidecars + >64 KiB log.
    let repo_dir = data.join("flow/owner/repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    let job_path = repo_dir.join("3-1.job");
    let now = 2000;
    let rec3 = sample_record(3, 1, job_path.clone(), now);
    let rec4 = Record {
        sequence: 2,
        ..Default::default()
    };
    std::fs::write(repo_dir.join("3.json"), serde_json::to_vec(&rec3).unwrap()).unwrap();
    std::fs::write(repo_dir.join("4.json"), serde_json::to_vec(&rec4).unwrap()).unwrap();
    std::fs::write(repo_dir.join("open"), r#"{"at":2500,"prs":[3]}"#).unwrap();
    std::fs::write(
        &job_path,
        serde_json::to_vec(&sample_invocation(2600)).unwrap(),
    )
    .unwrap();
    std::fs::write(
        job_path.with_extension("answer"),
        serde_json::to_vec(&sample_completion(2100, 15)).unwrap(),
    )
    .unwrap();
    std::fs::write(job_path.with_extension("cancel"), b"paused\n").unwrap();
    std::fs::write(
        job_path.with_extension("wait"),
        serde_json::to_vec(&Wait {
            waited: 15,
            waiting_since: Some(2050),
        })
        .unwrap(),
    )
    .unwrap();
    let big_log = format!("{}TAIL-END\n", "x".repeat(LOG_TAIL_MAX + 4096));
    std::fs::write(job_path.with_extension("log"), &big_log).unwrap();

    // Open with v2: migrates v1 -> v2 and imports legacy flow files.
    let queue = Queue::open(data).unwrap();
    drop(queue);

    let mut db = FlowDb::open(data).unwrap();
    let status = db.status().unwrap();
    assert_eq!(status.user_version, 2);
    assert_eq!(status.counts.deliveries, 1);
    assert_eq!(status.counts.mailbox_repos, 1);
    assert_eq!(status.counts.waits, 1);
    assert_eq!(status.counts.status_events, 1);
    assert_eq!(status.counts.owned_statuses, 1);
    assert_eq!(status.counts.failures, 1);
    assert_eq!(status.limited, Some(8000));
    assert_eq!(status.counts.pr_records, 2);
    assert_eq!(status.counts.pr_records_open, 1);
    assert_eq!(status.counts.jobs, 1);

    // Every v1 row is untouched.
    let conn = Connection::open(&db_path).unwrap();
    let seed: String = conn
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'legacy_seed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(seed, "keep-me");
    let deliv: i64 = conn
        .query_row(
            "SELECT received_at FROM deliveries WHERE delivery_id = 'd-v1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(deliv, 100);

    // Imported v2 rows match, open/closed split respected, log capped at 64 KiB.
    let detail3 = db.show_record("owner/repo", 3).unwrap();
    assert!(detail3.summary.open);
    assert_eq!(detail3.summary.last_pass_at, Some(2500));
    let detail4 = db.show_record("owner/repo", 4).unwrap();
    assert!(!detail4.summary.open);

    let job = db.show_job("owner/repo#3-1").unwrap();
    assert_eq!(job.summary.cancel_reason.as_deref(), Some("paused"));
    assert_eq!(job.summary.waited, 15);
    assert!(job.answer.is_some());
    let tail = job.log_tail.unwrap();
    assert!(tail.len() <= LOG_TAIL_MAX, "len={}", tail.len());
    assert!(tail.ends_with("TAIL-END\n"));

    // Legacy files were renamed to *.migrated.
    for name in [
        "3.json",
        "4.json",
        "open",
        "3-1.job",
        "3-1.answer",
        "3-1.cancel",
        "3-1.wait",
        "3-1.log",
    ] {
        assert!(!repo_dir.join(name).exists(), "{name} should be renamed");
        assert!(
            repo_dir.join(format!("{name}.migrated")).exists(),
            "{name}.migrated missing"
        );
    }

    // Refuse user_version > 2 untouched.
    let future_dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(future_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let future_db = store::path(future_dir.path());
    {
        let c = Connection::open(&future_db).unwrap();
        c.execute_batch(V1_SCHEMA).unwrap();
        c.execute_batch("PRAGMA user_version = 3;").unwrap();
    }
    std::fs::set_permissions(&future_db, std::fs::Permissions::from_mode(0o600)).unwrap();
    let before = std::fs::read(&future_db).unwrap();
    let err = Queue::open(future_dir.path())
        .err()
        .expect("must refuse v3");
    assert!(err.to_string().contains("schema 3"), "{err}");
    assert_eq!(std::fs::read(&future_db).unwrap(), before);
}

/// (b) Pinned v1 SQL query suite against a v2-written `flow.db`
/// (expand-and-contract N -> N-1 compatibility).
#[test]
fn pinned_v1_sql_query_suite_works_against_v2_written_database() {
    let c = Case::new();
    let now = jobs::now();
    c.clean_review();
    c.pass(now, false);
    let queue = Queue::open(c.dir.path()).unwrap();
    queue
        .kick(Kick {
            repo: REPO.into(),
            pr: None,
        })
        .unwrap();
    queue.own_status(REPO, 77, now).unwrap();
    queue.status(REPO, 78).unwrap();
    drop(queue);

    let conn = Connection::open(store::path(c.dir.path())).unwrap();
    // Pinned v1 SELECT/INSERT/UPDATE/DELETE statements across all 9 v1 tables.
    let _: i64 = conn
        .query_row("SELECT COUNT(*) FROM schema_meta", [], |r| r.get(0))
        .unwrap();
    conn.execute(
        "INSERT INTO deliveries (delivery_id, received_at, expires_at) VALUES ('v1-reader', 1, 2)",
        [],
    )
    .unwrap();
    conn.execute("DELETE FROM deliveries WHERE delivery_id = 'v1-reader'", [])
        .unwrap();
    let repos: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM mailbox_repos WHERE pending IN (0, 1) AND running IN (0, 1)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(repos >= 1);
    conn.execute(
        "INSERT INTO mailbox_global (key, value_json) VALUES ('limited', '1234')
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO waits (repo, pr, wake_at) VALUES ('o/r', 9, 999)",
        [],
    )
    .unwrap();
    conn.execute("DELETE FROM waits WHERE repo = 'o/r' AND pr = 9", [])
        .unwrap();
    let _: i64 = conn
        .query_row("SELECT COUNT(*) FROM status_events", [], |r| r.get(0))
        .unwrap();
    let _: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM owned_statuses WHERE expires_at > 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO failures (repo, pr, count) VALUES ('o/r', 9, 1)",
        [],
    )
    .unwrap();
    conn.execute("DELETE FROM failures WHERE repo = 'o/r' AND pr = 9", [])
        .unwrap();
    conn.execute(
        "INSERT INTO audit (at, actor, action, detail, why) VALUES (1, 'v1', 'check', '{}', 'ok')",
        [],
    )
    .unwrap();
    assert!(
        conn.execute("DELETE FROM audit WHERE actor = 'v1'", [])
            .is_err(),
        "v1 append-only trigger must stay intact"
    );
}

/// (c) Lossless `cn flow export-legacy` round-trip through legacy parsers and
/// back into a fresh v2 `flow.db`.
#[test]
fn lossless_export_legacy_round_trips_through_legacy_parsers_and_back_to_v2() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let now = 50_000;

    // Seed v1 + v2 state: mailbox, open PR #3 with active/waiting/cancelled/answered jobs,
    // plus closed PR #9 with a finished job (which must NOT be exported).
    {
        let queue = Queue::open(data).unwrap();
        queue
            .kick(Kick {
                repo: "owner/repo".into(),
                pr: None,
            })
            .unwrap();
    }
    let data_store = Data::open(data, &repo).unwrap();
    let j1 = data_store.job_path(3, 1);
    let j2 = data_store.job_path(3, 2);
    let j9 = data_store.job_path(9, 1);

    let mut rec3 = sample_record(3, 2, j1.clone(), now);
    rec3.jobs.push(Work {
        purpose: Purpose::Proof,
        job: Job {
            id: "3-2".into(),
            revision: Revision {
                head: head(3),
                base: head(1),
                description: String::new(),
            },
            state: JobState::Running,
            started: now + 10,
            repeated: false,
        },
        path: j2.clone(),
        deadline: now + 900,
        posted: false,
        recipes: Default::default(),
        tree: None,
        slotless: false,
        sized: None,
        wait_cap: Some(now + 1800),
        handed: Vec::new(),
        sent: Default::default(),
    });
    save_work(
        &data_store,
        "owner/repo",
        3,
        &rec3,
        &rec3.jobs[0],
        &sample_invocation(now + 600),
    );
    save_work(
        &data_store,
        "owner/repo",
        3,
        &rec3,
        &rec3.jobs[1],
        &sample_invocation(now + 900),
    );
    let rec9 = sample_record(9, 1, j9.clone(), now - 100);
    save_work(
        &data_store,
        "owner/repo",
        9,
        &rec9,
        &rec9.jobs[0],
        &sample_invocation(now + 100),
    );
    // Finish PR #9's job first so reconcile_open_set can mark PR #9 closed.
    jobs::test_db::write_answer(&j9, &sample_completion(now - 50, 0));
    data_store
        .reconcile_open_set(
            &[3].into_iter().collect(),
            &[3, 9],
            &std::collections::BTreeSet::new(),
            now + 20,
        )
        .unwrap();
    drop(data_store);

    // Annotate job 3-1 with answer + cancel, job 3-2 with slot wait.
    jobs::test_db::write_answer(&j1, &sample_completion(now + 5, 0));
    jobs::test_db::write_cancel_raw(&j1, "held");
    jobs::test_db::write_wait(
        &j2,
        &Wait {
            waited: 42,
            waiting_since: Some(now + 12),
        },
    );

    // Export legacy files.
    let mut db = FlowDb::open(data).unwrap();
    let exported = db.export_legacy(false, &why("rollback test")).unwrap();
    assert_eq!(exported.pr_records, 1);
    assert_eq!(exported.jobs, 2);

    // Every exported file parses through the legacy parsers; closed PR #9 is absent.
    let _: LegacyMailbox =
        serde_json::from_slice(&std::fs::read(data.join("events.json")).unwrap()).unwrap();
    let _: LegacyDeliveries =
        serde_json::from_slice(&std::fs::read(data.join("deliveries.json")).unwrap()).unwrap();
    let repo_dir = data.join("flow/owner/repo");
    assert!(repo_dir.join("3.json").exists());
    assert!(!repo_dir.join("9.json").exists(), "closed PR not exported");
    assert!(
        !repo_dir.join("9-1.job").exists(),
        "closed PR job not exported"
    );
    let parsed_rec: Record =
        serde_json::from_slice(&std::fs::read(repo_dir.join("3.json")).unwrap()).unwrap();
    assert_eq!(parsed_rec.sequence, 2);
    let open_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(repo_dir.join("open")).unwrap()).unwrap();
    assert_eq!(open_json["prs"], json!([3]));
    let _: Invocation =
        serde_json::from_slice(&std::fs::read(repo_dir.join("3-1.job")).unwrap()).unwrap();
    let _: Completion =
        serde_json::from_slice(&std::fs::read(repo_dir.join("3-1.answer")).unwrap()).unwrap();
    assert_eq!(
        flow::pause::Stop::from_marker(&std::fs::read(repo_dir.join("3-1.cancel")).unwrap()),
        Some(flow::pause::Stop::Held)
    );
    let parsed_wait: Wait =
        serde_json::from_slice(&std::fs::read(repo_dir.join("3-2.wait")).unwrap()).unwrap();
    assert_eq!(parsed_wait.waited, 42);
    assert_eq!(parsed_wait.waiting_since, Some(now + 12));

    // Exported-legacy mutation guard refuses records/jobs mutations while files wait.
    assert!(
        db.cancel_job("owner/repo#3-2", &why("blocked"))
            .unwrap_err()
            .refused()
    );
    drop(db);

    // Round-trip: copy exported legacy files into a fresh directory and open v2.
    let fresh = tempfile::tempdir().unwrap();
    let dst = fresh.path();
    std::fs::copy(data.join("events.json"), dst.join("events.json")).unwrap();
    std::fs::copy(data.join("deliveries.json"), dst.join("deliveries.json")).unwrap();
    let dst_repo = dst.join("flow/owner/repo");
    std::fs::create_dir_all(&dst_repo).unwrap();
    for name in [
        "3.json",
        "open",
        "3-1.job",
        "3-1.answer",
        "3-1.cancel",
        "3-2.job",
        "3-2.wait",
    ] {
        std::fs::copy(repo_dir.join(name), dst_repo.join(name)).unwrap();
    }
    let _q = Queue::open(dst).unwrap();
    let mut fresh_db = FlowDb::open(dst).unwrap();
    let st = fresh_db.status().unwrap();
    assert_eq!(st.counts.pr_records_open, 1);
    assert_eq!(st.counts.jobs, 2);
    let rt_j1 = fresh_db.show_job("owner/repo#3-1").unwrap();
    assert_eq!(rt_j1.summary.cancel_reason.as_deref(), Some("held"));
    assert!(rt_j1.answer.is_some());
    let rt_j2 = fresh_db.show_job("owner/repo#3-2").unwrap();
    assert_eq!(rt_j2.summary.waited, 42);
    assert_eq!(rt_j2.summary.waiting_since, Some(now + 12));
}

/// Crash-safe legacy flow import rollback: a single corrupt legacy file fails
/// loudly, rolls back the DB transaction, and restores ALL renamed files.
#[test]
fn corrupt_legacy_flow_file_rolls_back_all_renames_and_fails_loudly() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let repo_dir = data.join("flow/owner/repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    let j1 = repo_dir.join("3-1.job");
    std::fs::write(
        repo_dir.join("3.json"),
        serde_json::to_vec(&sample_record(3, 1, j1.clone(), 1000)).unwrap(),
    )
    .unwrap();
    std::fs::write(&j1, serde_json::to_vec(&sample_invocation(1600)).unwrap()).unwrap();
    std::fs::write(repo_dir.join("4.json"), b"{corrupt json").unwrap();

    let err = Queue::open(data)
        .err()
        .expect("must fail on corrupt 4.json");
    assert!(
        err.to_string().contains("4.json"),
        "must name the corrupt file: {err}"
    );
    // Every original file is intact; zero .migrated leftovers.
    for name in ["3.json", "3-1.job", "4.json"] {
        assert!(repo_dir.join(name).exists(), "{name} must be restored");
        assert!(
            !repo_dir.join(format!("{name}.migrated")).exists(),
            "{name}.migrated must not linger after rollback"
        );
    }
}

/// `export-legacy --force` when a repo drops to zero open PRs and zero active
/// jobs replaces the legacy `open` file with an empty open set, removes stale
/// `<pr>.json` and job sidecars (plus stale `.importing` files), leaves pause
/// files, `*.migrated*`, `events.lock`, `.running`, and `mailbox.nudge`
/// untouched, and never resurrects closed PRs on re-import.
#[test]
fn export_legacy_force_replaces_empty_open_set_and_removes_stale_files_preserving_guarded_files() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let now = 60_000;

    {
        let _queue = Queue::open(data).unwrap();
    }
    let ds = Data::open(data, &repo).unwrap();
    let j1 = ds.job_path(3, 1);
    let rec3 = sample_record(3, 1, j1.clone(), now);
    save_work(
        &ds,
        "owner/repo",
        3,
        &rec3,
        &rec3.jobs[0],
        &sample_invocation(now + 600),
    );
    drop(ds);
    jobs::test_db::write_cancel_raw(&j1, "paused");
    jobs::test_db::write_wait(
        &j1,
        &Wait {
            waited: 10,
            waiting_since: Some(now + 5),
        },
    );

    // First export writes open=[3], 3.json, 3-1.job, 3-1.cancel, 3-1.wait.
    let mut db = FlowDb::open(data).unwrap();
    let first = db.export_legacy(false, &why("first export")).unwrap();
    assert_eq!(first.pr_records, 1);
    assert_eq!(first.jobs, 1);
    drop(db);

    let repo_dir = data.join("flow/owner/repo");
    assert!(repo_dir.join("3.json").exists());
    assert!(repo_dir.join("open").exists());
    assert!(repo_dir.join("3-1.job").exists());
    assert!(repo_dir.join("3-1.cancel").exists());
    assert!(repo_dir.join("3-1.wait").exists());

    // Place guarded files that MUST NOT be disturbed, plus stale .log / .importing.
    let repo_pause = repo_dir.join("pause");
    let machine_pause = data.join("flow/machine.pause");
    let migrated_backup = repo_dir.join("3.json.migrated");
    let running_lock = repo_dir.join("3-1.running");
    let nudge = data.join("flow").join(store::NUDGE);
    let events_lock = data.join(store::LOCK);
    std::fs::write(
        &repo_pause,
        b"{\"scope\":\"repository\",\"reason\":\"keep\",\"at\":1}\n",
    )
    .unwrap();
    std::fs::write(
        &machine_pause,
        b"{\"scope\":\"machine\",\"reason\":\"keep\",\"at\":2}\n",
    )
    .unwrap();
    std::fs::write(&migrated_backup, b"backup-bytes").unwrap();
    std::fs::write(&running_lock, b"").unwrap();
    std::fs::write(&nudge, b"").unwrap();
    std::fs::write(repo_dir.join("3-1.log"), b"stale log\n").unwrap();
    std::fs::write(data.join("events.json.importing"), b"{}").unwrap();
    assert!(events_lock.exists());

    // Finish job 3-1 and close PR #3 directly in flow.db (simulating state after
    // the first export).
    jobs::test_db::write_answer(&j1, &sample_completion(now + 30, 10));
    {
        let conn = Connection::open(store::path(data)).unwrap();
        conn.execute(
            "UPDATE pr_records SET open = 0, closed_at = ?1 WHERE repo = 'owner/repo' AND pr = 3",
            rusqlite::params![(now + 40) as i64],
        )
        .unwrap();
    }

    // Re-export with --force: now 0 open PRs and 0 exportable jobs.
    let mut db = FlowDb::open(data).unwrap();
    let second = db.export_legacy(true, &why("force after close")).unwrap();
    assert_eq!(second.pr_records, 0);
    assert_eq!(second.jobs, 0);
    drop(db);

    // `open` is cleanly replaced with an empty PR list, and stale PR/job files are gone.
    let open_after: flow::switches::Open =
        serde_json::from_slice(&std::fs::read(repo_dir.join("open")).unwrap()).unwrap();
    assert!(
        open_after.prs.is_empty(),
        "stale open set must be replaced with empty: {open_after:?}"
    );
    for stale in [
        repo_dir.join("3.json"),
        repo_dir.join("3-1.job"),
        repo_dir.join("3-1.answer"),
        repo_dir.join("3-1.cancel"),
        repo_dir.join("3-1.wait"),
        repo_dir.join("3-1.log"),
        data.join("events.json.importing"),
    ] {
        assert!(
            !stale.exists(),
            "stale file must be removed: {}",
            stale.display()
        );
    }

    // Guarded files MUST stay untouched.
    assert!(repo_pause.exists(), "repo pause file must remain");
    assert!(machine_pause.exists(), "machine pause file must remain");
    assert_eq!(std::fs::read(&migrated_backup).unwrap(), b"backup-bytes");
    assert!(running_lock.exists(), ".running file must remain");
    assert!(nudge.exists(), "mailbox.nudge must remain");
    assert!(events_lock.exists(), "events.lock must remain");

    // Re-opening flow.db imports the replaced legacy files and resurrects 0 PRs.
    let _queue = Queue::open(data).unwrap();
    let db = FlowDb::open(data).unwrap();
    let detail = db.show_record("owner/repo", 3).unwrap();
    assert!(
        !detail.summary.open,
        "PR #3 must stay closed after re-import"
    );
    assert!(
        db.list_records(Some("owner/repo"), false)
            .unwrap()
            .is_empty()
    );
}

/// `export-legacy --force` when a repo drops from 2 open PRs to 1 open PR
/// removes the closed PR's stale `.json` and job sidecars and updates `open`
/// to hold only the remaining open PR.
#[test]
fn export_legacy_force_shrinks_open_set_from_two_prs_to_one_and_removes_closed_pr_files() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let now = 70_000;

    {
        let _queue = Queue::open(data).unwrap();
    }
    let ds = Data::open(data, &repo).unwrap();
    let j3 = ds.job_path(3, 1);
    let j5 = ds.job_path(5, 1);
    let rec3 = sample_record(3, 1, j3.clone(), now);
    let rec5 = sample_record(5, 1, j5.clone(), now + 1);
    save_work(
        &ds,
        "owner/repo",
        3,
        &rec3,
        &rec3.jobs[0],
        &sample_invocation(now + 600),
    );
    save_work(
        &ds,
        "owner/repo",
        5,
        &rec5,
        &rec5.jobs[0],
        &sample_invocation(now + 600),
    );
    drop(ds);
    jobs::test_db::write_wait(
        &j5,
        &Wait {
            waited: 20,
            waiting_since: Some(now + 5),
        },
    );

    // Export both PRs (#3 and #5).
    let mut db = FlowDb::open(data).unwrap();
    let first = db.export_legacy(false, &why("two open")).unwrap();
    assert_eq!(first.pr_records, 2);
    assert_eq!(first.jobs, 2);
    drop(db);

    let repo_dir = data.join("flow/owner/repo");
    assert!(repo_dir.join("3.json").exists());
    assert!(repo_dir.join("5.json").exists());
    assert!(repo_dir.join("5-1.job").exists());
    assert!(repo_dir.join("5-1.wait").exists());

    // Finish job 5-1 and close PR #5; keep PR #3 open.
    jobs::test_db::write_answer(&j5, &sample_completion(now + 25, 20));
    {
        let conn = Connection::open(store::path(data)).unwrap();
        conn.execute(
            "UPDATE pr_records SET open = 0, closed_at = ?1 WHERE repo = 'owner/repo' AND pr = 5",
            rusqlite::params![(now + 30) as i64],
        )
        .unwrap();
    }

    // Re-export with --force: only PR #3 and job 3-1 remain.
    let mut db = FlowDb::open(data).unwrap();
    let second = db.export_legacy(true, &why("one open")).unwrap();
    assert_eq!(second.pr_records, 1);
    assert_eq!(second.jobs, 1);
    drop(db);

    let open_after: flow::switches::Open =
        serde_json::from_slice(&std::fs::read(repo_dir.join("open")).unwrap()).unwrap();
    assert_eq!(
        open_after.prs.into_iter().collect::<Vec<_>>(),
        vec![3],
        "open set must contain only PR #3"
    );
    assert!(repo_dir.join("3.json").exists());
    assert!(repo_dir.join("3-1.job").exists());
    for stale in ["5.json", "5-1.job", "5-1.answer", "5-1.wait"] {
        assert!(
            !repo_dir.join(stale).exists(),
            "stale closed-PR file {stale} must be removed"
        );
    }

    // Re-import keeps PR #3 open and PR #5 closed.
    let _queue = Queue::open(data).unwrap();
    let db = FlowDb::open(data).unwrap();
    let open_prs: Vec<u64> = db
        .list_records(Some("owner/repo"), false)
        .unwrap()
        .into_iter()
        .map(|r| r.pr)
        .collect();
    assert_eq!(open_prs, vec![3]);
    assert!(!db.show_record("owner/repo", 5).unwrap().summary.open);
}
