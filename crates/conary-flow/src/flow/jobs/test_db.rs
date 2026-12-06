//! `flow.db`'s job records as tests read and break them by hand.

use super::*;

/// Reads raw `answer_json` from `flow.db` (or `.answer` file if standalone).
pub(crate) fn read_answer_raw(path: &Path) -> Option<String> {
    if let Some(loc) = job_store::JobLoc::from_path(path) {
        let (conn, _) = store::connect_readonly(&loc.data).unwrap()?;
        return rusqlite::OptionalExtension::optional(conn.query_row(
            "SELECT answer_json FROM jobs WHERE repo = ?1 AND pr = ?2 AND seq = ?3",
            rusqlite::params![loc.repo, loc.pr as i64, loc.seq as i64],
            |row| row.get::<_, Option<String>>(0),
        ))
        .unwrap()
        .flatten();
    }
    std::fs::read_to_string(path.with_extension("answer")).ok()
}

/// Reads and parses `Completion` from `flow.db` (or `.answer` file).
pub(crate) fn read_answer(path: &Path) -> Completion {
    serde_json::from_str(&read_answer_raw(path).expect("answer present")).unwrap()
}

/// Writes raw `answer_json` into `flow.db` (replacing any existing answer,
/// including corrupt JSON for degraded-path tests).
pub(crate) fn write_answer_raw(path: &Path, raw: &str, state: &str, ended_at: u64) {
    if let Some(loc) = job_store::JobLoc::from_path(path) {
        let conn = store::connect_existing_rw(&loc.data).unwrap();
        let updated = conn
            .execute(
                "UPDATE jobs SET answer_json = ?1, state = ?2, ended_at = ?3, waiting_since = NULL, updated_at = ?4
                 WHERE repo = ?5 AND pr = ?6 AND seq = ?7",
                rusqlite::params![
                    raw,
                    state,
                    ended_at as i64,
                    now() as i64,
                    loc.repo,
                    loc.pr as i64,
                    loc.seq as i64,
                ],
            )
            .unwrap();
        if updated == 0 {
            // Insert a synthetic job row if the test constructed a `Work` without `Pass::start`.
            let req = r#"{"executable":"/bin/true","task":{"kind":"describe"},"choice":null,"deadline":0,"response_bytes":65536}"#;
            job_store::upsert(
                &conn,
                &job_store::NewJob {
                    repo: &loc.repo,
                    pr: loc.pr,
                    seq: loc.seq,
                    purpose: "proof",
                    state,
                    started_at: 0,
                    ended_at: Some(ended_at),
                    deadline: 0,
                    wait_cap: None,
                    waited: 0,
                    waiting_since: None,
                    posted: false,
                    request_json: req,
                    answer_json: Some(raw),
                    cancel_reason: None,
                    log_tail: None,
                    updated_at: now(),
                },
            )
            .unwrap();
        }
        return;
    }
    std::fs::write(path.with_extension("answer"), raw).unwrap();
}

/// Writes a typed `Completion` into `flow.db` (or `.answer` file).
pub(crate) fn write_answer(path: &Path, completion: &Completion) {
    let state = match &completion.result {
        Some(Ok(_)) => "done",
        Some(Err(_)) => "failed",
        None => "running",
    };
    write_answer_raw(
        path,
        &serde_json::to_string(completion).unwrap(),
        state,
        completion.at,
    );
}

/// Reads `cancel_reason` from `flow.db` (or `.cancel` file).
pub(crate) fn read_cancel(path: &Path) -> Option<String> {
    if let Some(loc) = job_store::JobLoc::from_path(path) {
        let (conn, _) = store::connect_readonly(&loc.data).unwrap()?;
        return job_store::load(&conn, &loc.repo, loc.pr, loc.seq)
            .unwrap()
            .and_then(|r| r.summary.cancel_reason);
    }
    std::fs::read_to_string(path.with_extension("cancel"))
        .ok()
        .map(|s| s.trim_end().to_owned())
}

/// Writes `cancel_reason` into `flow.db` (allowing arbitrary strings for
/// corrupt-marker tests).
pub(crate) fn write_cancel_raw(path: &Path, reason: &str) {
    if let Some(loc) = job_store::JobLoc::from_path(path) {
        let conn = store::connect_existing_rw(&loc.data).unwrap();
        conn.execute(
            "UPDATE jobs SET cancel_reason = ?1, updated_at = ?2
             WHERE repo = ?3 AND pr = ?4 AND seq = ?5",
            rusqlite::params![
                reason,
                now() as i64,
                loc.repo,
                loc.pr as i64,
                loc.seq as i64
            ],
        )
        .unwrap();
        return;
    }
    std::fs::write(path.with_extension("cancel"), format!("{reason}\n")).unwrap();
}

/// Writes `Wait` into `flow.db` (or `.wait` file).
pub(crate) fn write_wait(path: &Path, wait: &Wait) {
    if let Some(loc) = job_store::JobLoc::from_path(path) {
        let conn = store::connect_existing_rw(&loc.data).unwrap();
        conn.execute(
            "UPDATE jobs SET waited = ?1, waiting_since = ?2, updated_at = ?3
             WHERE repo = ?4 AND pr = ?5 AND seq = ?6",
            rusqlite::params![
                wait.waited as i64,
                wait.waiting_since.map(|v| v as i64),
                now() as i64,
                loc.repo,
                loc.pr as i64,
                loc.seq as i64,
            ],
        )
        .unwrap();
        return;
    }
    std::fs::write(
        path.with_extension("wait"),
        serde_json::to_vec(wait).unwrap(),
    )
    .unwrap();
}

/// Corrupts `record_json` directly in `flow.db` for degraded-record tests.
pub(crate) fn corrupt_record(root: &Path, repo: &str, pr: u64, bad_json: &str) {
    let conn = store::connect_existing_rw(root).unwrap();
    conn.execute(
        "INSERT INTO pr_records (repo, pr, open, sequence, record_json, updated_at)
         VALUES (?1, ?2, 1, 0, ?3, ?4)
         ON CONFLICT (repo, pr) DO UPDATE SET record_json = excluded.record_json",
        rusqlite::params![repo.to_lowercase(), pr as i64, bad_json, now() as i64],
    )
    .unwrap();
}

pub(crate) fn read_record_raw(root: &Path, repo: &str, pr: u64) -> String {
    let (conn, _) = store::connect_readonly(root).unwrap().unwrap();
    store::records::load_json(&conn, repo, pr).unwrap().unwrap()
}

pub(crate) fn clear_answer(path: &Path) {
    if let Some(loc) = job_store::JobLoc::from_path(path) {
        let conn = store::connect_existing_rw(&loc.data).unwrap();
        conn.execute(
            "UPDATE jobs SET answer_json = NULL, ended_at = NULL, state = 'running', updated_at = ?1
             WHERE repo = ?2 AND pr = ?3 AND seq = ?4",
            rusqlite::params![now() as i64, loc.repo, loc.pr as i64, loc.seq as i64],
        )
        .unwrap();
        return;
    }
    let _ = std::fs::remove_file(path.with_extension("answer"));
}

pub(crate) fn clear_cancel(path: &Path) {
    if let Some(loc) = job_store::JobLoc::from_path(path) {
        let conn = store::connect_existing_rw(&loc.data).unwrap();
        conn.execute(
            "UPDATE jobs SET cancel_reason = NULL, updated_at = ?1
             WHERE repo = ?2 AND pr = ?3 AND seq = ?4",
            rusqlite::params![now() as i64, loc.repo, loc.pr as i64, loc.seq as i64],
        )
        .unwrap();
        return;
    }
    let _ = std::fs::remove_file(path.with_extension("cancel"));
}

pub(crate) fn rewrite_request(path: &Path, json: &str) {
    if let Some(loc) = job_store::JobLoc::from_path(path) {
        let conn = store::connect_existing_rw(&loc.data).unwrap();
        conn.execute(
            "UPDATE jobs SET request_json = ?1, updated_at = ?2
             WHERE repo = ?3 AND pr = ?4 AND seq = ?5",
            rusqlite::params![json, now() as i64, loc.repo, loc.pr as i64, loc.seq as i64],
        )
        .unwrap();
        return;
    }
    std::fs::write(path, json).unwrap();
}

pub(crate) fn copy_job(from: &Path, to: &Path) {
    if let (Some(src), Some(dst)) = (
        job_store::JobLoc::from_path(from),
        job_store::JobLoc::from_path(to),
    ) {
        let conn = store::connect_existing_rw(&src.data).unwrap();
        let row = job_store::load(&conn, &src.repo, src.pr, src.seq)
            .unwrap()
            .unwrap();
        job_store::upsert(
            &conn,
            &job_store::NewJob {
                repo: &dst.repo,
                pr: dst.pr,
                seq: dst.seq,
                purpose: &row.summary.purpose,
                state: &row.summary.state,
                started_at: row.summary.started_at,
                ended_at: row.summary.ended_at,
                deadline: row.summary.deadline,
                wait_cap: row.summary.wait_cap,
                waited: row.summary.waited,
                waiting_since: row.summary.waiting_since,
                posted: row.summary.posted,
                request_json: &row.request_json,
                answer_json: row.answer_json.as_deref(),
                cancel_reason: row.summary.cancel_reason.as_deref(),
                log_tail: row.log_tail.as_deref(),
                updated_at: now(),
            },
        )
        .unwrap();
        return;
    }
    std::fs::copy(from, to).unwrap();
}

pub(crate) fn corrupt_wait(path: &Path) {
    if let Some(loc) = job_store::JobLoc::from_path(path) {
        let conn = store::connect_existing_rw(&loc.data).unwrap();
        conn.execute(
            "UPDATE jobs SET waiting_since = -1, updated_at = ?1
             WHERE repo = ?2 AND pr = ?3 AND seq = ?4",
            rusqlite::params![now() as i64, loc.repo, loc.pr as i64, loc.seq as i64],
        )
        .unwrap();
        return;
    }
    std::fs::write(path.with_extension("wait"), b"{not json").unwrap();
}
