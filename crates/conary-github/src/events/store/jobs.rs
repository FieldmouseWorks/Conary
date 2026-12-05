//! Worker job records kept in `flow.db`'s `jobs` table (schema v2).
//!
//! Workers update their own `jobs` row directly in `flow.db` via SQLite WAL
//! (eliminating lingering `.job`, `.answer`, `.cancel`, `.wait`, `.log`
//! sidecar files), while an ephemeral kernel-`flock`ed `.running` file exists
//! only while a worker process is alive.

use std::path::{Path, PathBuf};

use conary_core::plugin::Task;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use super::{DB, Result, int, uint};
use crate::flow::Kind;
use crate::flow::Stuck;
use crate::flow::jobs::Purpose;
use crate::flow::pause::Stop;

/// Maximum bytes kept in `jobs.log_tail` (64 KiB).
pub const LOG_TAIL_MAX: usize = 65_536;

/// Canonical location of a DB-backed flow job derived from its path
/// `<data>/flow/<owner>/<repo>/<pr>-<seq>.job`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JobLoc {
    pub data: PathBuf,
    pub repo: String,
    pub pr: u64,
    pub seq: u64,
}

impl JobLoc {
    /// Parses `<data>/flow/<owner>/<repo>/<pr>-<seq>.job` when `<data>/flow.db`
    /// exists on disk. Returns `None` for standalone file-based job invocations.
    pub(crate) fn from_path(path: &Path) -> Option<Self> {
        if path.extension().and_then(|e| e.to_str()) != Some("job") {
            return None;
        }
        let stem = path.file_stem()?.to_str()?;
        let (pr_s, seq_s) = stem.split_once('-')?;
        let pr: u64 = pr_s.parse().ok()?;
        let seq: u64 = seq_s.parse().ok()?;
        let dir = path.parent()?;
        let (data, repo) = Self::from_dir(dir)?;
        Some(Self {
            data,
            repo,
            pr,
            seq,
        })
    }

    /// Parses `<data>/flow/<owner>/<repo>` when `<data>/flow.db` exists.
    pub(crate) fn from_dir(dir: &Path) -> Option<(PathBuf, String)> {
        let name = dir.file_name()?.to_str()?;
        let owner_dir = dir.parent()?;
        let owner = owner_dir.file_name()?.to_str()?;
        let flow_dir = owner_dir.parent()?;
        if flow_dir.file_name()?.to_str()? != "flow" {
            return None;
        }
        let data = flow_dir.parent()?.to_path_buf();
        if !data.join(DB).is_file() {
            return None;
        }
        Some((data, format!("{owner}/{name}").to_lowercase()))
    }

    /// Globally unique `jobs.job_id`: `<owner>/<repo>#<pr>-<seq>`.
    pub(crate) fn job_id(&self) -> String {
        format_job_id(&self.repo, self.pr, self.seq)
    }
}

/// Formats `jobs.job_id`: `<owner>/<repo>#<pr>-<seq>` (lowercased repo).
pub(crate) fn format_job_id(repo: &str, pr: u64, seq: u64) -> String {
    format!("{}#{pr}-{seq}", repo.to_lowercase())
}

/// Parses `<owner>/<repo>#<pr>-<seq>` into `(lowercased_repo, pr, seq)`.
pub(crate) fn parse_job_id(id: &str) -> Option<(String, u64, u64)> {
    let (repo, rest) = id.split_once('#')?;
    if !repo.contains('/') {
        return None;
    }
    let (pr_s, seq_s) = rest.split_once('-')?;
    Some((repo.to_lowercase(), pr_s.parse().ok()?, seq_s.parse().ok()?))
}

/// Human-readable canonical string for [`Purpose`].
pub(crate) fn purpose_str(purpose: &Purpose) -> &'static str {
    match purpose {
        Purpose::Fix(Kind::Findings) => "fix:findings",
        Purpose::Fix(Kind::Red) => "fix:red",
        Purpose::Fix(Kind::JudgeFailure) => "fix:judge_failure",
        Purpose::Fix(Kind::Description) => "fix:description",
        Purpose::Fix(Kind::Conflict) => "fix:conflict",
        Purpose::Fix(Kind::Judge) => "fix:judge",
        Purpose::Fix(Kind::Proof) => "fix:proof",
        Purpose::Fix(Kind::Stuck) => "fix:stuck",
        Purpose::Judge => "judge",
        Purpose::Proof => "proof",
        Purpose::Prepare => "prepare",
        Purpose::Stuck(Stuck::RoundLimit) => "stuck:round_limit",
        Purpose::Stuck(Stuck::FixGrowth) => "stuck:fix_growth",
        Purpose::Stuck(Stuck::RaisedAgain) => "stuck:raised_again",
        Purpose::Stuck(Stuck::Stall) => "stuck:stall",
    }
}

/// Fallback purpose string from a [`Task`] when no `Work` entry is available.
pub(crate) fn purpose_from_task(task: &Task) -> &'static str {
    match task {
        Task::Describe => "describe",
        Task::Fix { .. } => "fix",
        Task::Judge { .. } => "judge",
        Task::Proof { .. } => "proof",
        Task::Prepare { .. } => "prepare",
        Task::Job { .. } => "job",
        Task::Review { .. } => "review",
    }
}

/// Maps a flow [`Stop`] to `jobs.cancel_reason`.
pub(crate) fn cancel_reason_from_stop(stop: Stop) -> &'static str {
    match stop {
        Stop::Obsolete => "obsolete",
        Stop::Paused => "paused",
        Stop::Held => "held",
    }
}

/// Parses a `jobs.cancel_reason` string. Returns:
/// - `Ok(Some(stop))` for stop reasons (`obsolete`, `paused`, `held`, `operator`),
/// - `Ok(None)` for `deadline`,
/// - `Err(())` for unrecognized/corrupt values.
pub(crate) fn stop_from_cancel_reason(reason: &str) -> std::result::Result<Option<Stop>, ()> {
    match reason {
        "obsolete" | "operator" => Ok(Some(Stop::Obsolete)),
        "paused" => Ok(Some(Stop::Paused)),
        "held" => Ok(Some(Stop::Held)),
        "deadline" => Ok(None),
        _ => Err(()),
    }
}

/// Maps `jobs.cancel_reason` to the exact legacy `.cancel` marker bytes for
/// `cn flow export-legacy`.
pub(crate) fn legacy_cancel_marker(reason: &str) -> &'static [u8] {
    match reason {
        "paused" => b"paused\n",
        "held" => b"held\n",
        "deadline" => b"deadline\n",
        _ => b"obsolete\n",
    }
}

/// Caps raw log bytes to the final [`LOG_TAIL_MAX`] bytes of valid UTF-8.
pub fn cap_log_tail(bytes: &[u8]) -> String {
    let slice = if bytes.len() > LOG_TAIL_MAX {
        &bytes[bytes.len() - LOG_TAIL_MAX..]
    } else {
        bytes
    };
    let lossy = String::from_utf8_lossy(slice);
    if lossy.len() <= LOG_TAIL_MAX {
        return lossy.into_owned();
    }
    let mut start = lossy.len() - LOG_TAIL_MAX;
    while !lossy.is_char_boundary(start) {
        start += 1;
    }
    lossy[start..].to_owned()
}

/// Parameters for inserting a new row into `jobs`.
pub(crate) struct NewJob<'a> {
    pub repo: &'a str,
    pub pr: u64,
    pub seq: u64,
    pub purpose: &'a str,
    pub state: &'a str,
    pub started_at: u64,
    pub ended_at: Option<u64>,
    pub deadline: u64,
    pub wait_cap: Option<u64>,
    pub waited: u64,
    pub waiting_since: Option<u64>,
    pub posted: bool,
    pub request_json: &'a str,
    pub answer_json: Option<&'a str>,
    pub cancel_reason: Option<&'a str>,
    pub log_tail: Option<&'a str>,
    pub updated_at: u64,
}

/// Full row from `jobs`.
#[derive(Debug, Clone)]
pub(crate) struct JobRow {
    pub summary: JobSummary,
    pub request_json: String,
    pub answer_json: Option<String>,
    pub log_tail: Option<String>,
}

/// Compact summary row for `cn flow db jobs list` and `cn flow status`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct JobSummary {
    pub repo: String,
    pub pr: u64,
    pub seq: u64,
    pub job_id: String,
    pub purpose: String,
    pub state: String,
    pub started_at: u64,
    pub ended_at: Option<u64>,
    pub deadline: u64,
    pub wait_cap: Option<u64>,
    pub waited: u64,
    pub waiting_since: Option<u64>,
    pub posted: bool,
    pub cancel_reason: Option<String>,
    pub updated_at: u64,
}

/// Full job detail for `cn flow db jobs show`.
#[derive(Debug, Clone, Serialize)]
pub struct JobDetail {
    #[serde(flatten)]
    pub summary: JobSummary,
    pub alive: bool,
    pub request: serde_json::Value,
    pub answer: Option<serde_json::Value>,
    pub log_tail: Option<String>,
}

fn map_summary(row: &rusqlite::Row<'_>) -> Result<JobSummary> {
    let ended_at: Option<i64> = row.get(6)?;
    let wait_cap: Option<i64> = row.get(8)?;
    let waiting_since: Option<i64> = row.get(10)?;
    Ok(JobSummary {
        repo: row.get(0)?,
        pr: uint(row.get(1)?, "PR")?,
        seq: uint(row.get(2)?, "seq")?,
        job_id: row.get(3)?,
        purpose: row.get(4)?,
        state: row.get(5)?,
        started_at: uint(row.get(13)?, "started_at")?,
        ended_at: ended_at.map(|v| uint(v, "ended_at")).transpose()?,
        deadline: uint(row.get(7)?, "deadline")?,
        wait_cap: wait_cap.map(|v| uint(v, "wait_cap")).transpose()?,
        waited: uint(row.get(9)?, "waited")?,
        waiting_since: waiting_since
            .map(|v| uint(v, "waiting_since"))
            .transpose()?,
        posted: row.get::<_, i64>(11)? != 0,
        cancel_reason: row.get(12)?,
        updated_at: uint(row.get(14)?, "updated_at")?,
    })
}

const SELECT_SUMMARY: &str = "SELECT repo, pr, seq, job_id, purpose, state, ended_at, deadline,
                                     wait_cap, waited, waiting_since, posted, cancel_reason,
                                     started_at, updated_at
                              FROM jobs";

const SELECT_FULL: &str = "SELECT repo, pr, seq, job_id, purpose, state, ended_at, deadline,
                                  wait_cap, waited, waiting_since, posted, cancel_reason,
                                  started_at, updated_at, request_json, answer_json, log_tail
                           FROM jobs";

fn map_row(row: &rusqlite::Row<'_>) -> Result<JobRow> {
    Ok(JobRow {
        summary: map_summary(row)?,
        request_json: row.get(15)?,
        answer_json: row.get(16)?,
        log_tail: row.get(17)?,
    })
}

/// Inserts or replaces a row in `jobs`.
pub(crate) fn upsert(conn: &Connection, job: &NewJob<'_>) -> Result<()> {
    let repo = job.repo.to_lowercase();
    let job_id = format_job_id(&repo, job.pr, job.seq);
    conn.execute(
        "INSERT INTO jobs
             (repo, pr, seq, job_id, purpose, state, started_at, ended_at, deadline,
              wait_cap, waited, waiting_since, posted, request_json, answer_json,
              cancel_reason, log_tail, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
         ON CONFLICT (repo, pr, seq) DO UPDATE SET
             purpose = excluded.purpose,
             state = excluded.state,
             started_at = excluded.started_at,
             ended_at = excluded.ended_at,
             deadline = excluded.deadline,
             wait_cap = excluded.wait_cap,
             waited = excluded.waited,
             waiting_since = excluded.waiting_since,
             posted = excluded.posted,
             request_json = excluded.request_json,
             answer_json = excluded.answer_json,
             cancel_reason = excluded.cancel_reason,
             log_tail = COALESCE(excluded.log_tail, jobs.log_tail),
             updated_at = excluded.updated_at",
        params![
            repo,
            int(job.pr, "PR")?,
            int(job.seq, "seq")?,
            job_id,
            job.purpose,
            job.state,
            int(job.started_at, "started_at")?,
            job.ended_at.map(|v| int(v, "ended_at")).transpose()?,
            int(job.deadline, "deadline")?,
            job.wait_cap.map(|v| int(v, "wait_cap")).transpose()?,
            int(job.waited, "waited")?,
            job.waiting_since
                .map(|v| int(v, "waiting_since"))
                .transpose()?,
            i64::from(job.posted),
            job.request_json,
            job.answer_json,
            job.cancel_reason,
            job.log_tail,
            int(job.updated_at, "updated_at")?,
        ],
    )?;
    Ok(())
}

/// Loads one job row by `(repo, pr, seq)`.
pub(crate) fn load(conn: &Connection, repo: &str, pr: u64, seq: u64) -> Result<Option<JobRow>> {
    let mut stmt = conn.prepare_cached(&format!(
        "{SELECT_FULL} WHERE repo = ?1 AND pr = ?2 AND seq = ?3"
    ))?;
    let mut rows = stmt.query(params![
        repo.to_lowercase(),
        int(pr, "PR")?,
        int(seq, "seq")?
    ])?;
    match rows.next()? {
        Some(row) => Ok(Some(map_row(row)?)),
        None => Ok(None),
    }
}

/// Loads one job row by `job_id`.
pub(crate) fn load_by_id(conn: &Connection, job_id: &str) -> Result<Option<JobRow>> {
    let (repo, pr, seq) = match parse_job_id(job_id) {
        Some(parts) => parts,
        None => return Ok(None),
    };
    load(conn, &repo, pr, seq)
}

/// Loads all job rows for `(repo, pr)`, newest `seq` first.
pub(crate) fn for_pr(conn: &Connection, repo: &str, pr: u64) -> Result<Vec<JobRow>> {
    let mut stmt = conn.prepare_cached(&format!(
        "{SELECT_FULL} WHERE repo = ?1 AND pr = ?2 ORDER BY seq DESC"
    ))?;
    let mut rows = stmt.query(params![repo.to_lowercase(), int(pr, "PR")?])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(map_row(row)?);
    }
    Ok(out)
}

/// Loads every active/open job across all repos for `export-legacy`:
/// any job with `ended_at IS NULL` or belonging to an open PR.
pub(crate) fn load_exportable(conn: &Connection) -> Result<Vec<JobRow>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT_FULL}
         WHERE ended_at IS NULL
            OR EXISTS (
                SELECT 1 FROM pr_records
                WHERE pr_records.repo = jobs.repo
                  AND pr_records.pr = jobs.pr
                  AND pr_records.open = 1
            )
         ORDER BY repo ASC, pr ASC, seq ASC"
    ))?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(map_row(row)?);
    }
    Ok(out)
}

/// Updates wait state on a running job.
pub(crate) fn update_wait(
    conn: &Connection,
    repo: &str,
    pr: u64,
    seq: u64,
    waited: u64,
    waiting_since: Option<u64>,
    now: u64,
) -> Result<()> {
    conn.execute(
        "UPDATE jobs
         SET waited = ?4, waiting_since = ?5, updated_at = ?6
         WHERE repo = ?1 AND pr = ?2 AND seq = ?3 AND answer_json IS NULL",
        params![
            repo.to_lowercase(),
            int(pr, "PR")?,
            int(seq, "seq")?,
            int(waited, "waited")?,
            waiting_since.map(|v| int(v, "waiting_since")).transpose()?,
            int(now, "updated_at")?,
        ],
    )?;
    Ok(())
}

/// Records a job's completion once (`WHERE answer_json IS NULL`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn complete_once(
    conn: &Connection,
    repo: &str,
    pr: u64,
    seq: u64,
    state: &str,
    ended_at: u64,
    waited: u64,
    answer_json: &str,
    now: u64,
) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE jobs
         SET state = ?4,
             ended_at = ?5,
             waited = ?6,
             waiting_since = NULL,
             answer_json = ?7,
             updated_at = ?8
         WHERE repo = ?1 AND pr = ?2 AND seq = ?3 AND answer_json IS NULL",
        params![
            repo.to_lowercase(),
            int(pr, "PR")?,
            int(seq, "seq")?,
            state,
            int(ended_at, "ended_at")?,
            int(waited, "waited")?,
            answer_json,
            int(now, "updated_at")?,
        ],
    )?;
    Ok(changed > 0)
}

/// Records a deadline timeout on `(repo, pr, seq)`.
///
/// When `override_late` is `true` (the flow rejected a late worker answer
/// whose `answer.at > effective_deadline`), updates the row even though
/// `answer_json` was already populated, remaining idempotent once already
/// recorded as `timed_out` with matching `ended_at` and `answer_json`.
/// When `override_late` is `false` (no answer was observed before `deadline`),
/// updates only if no on-time answer (`ended_at <= deadline`) raced into place.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_timeout(
    conn: &Connection,
    repo: &str,
    pr: u64,
    seq: u64,
    ended_at: u64,
    waited: u64,
    answer_json: &str,
    override_late: bool,
    now: u64,
) -> Result<bool> {
    let sql = if override_late {
        "UPDATE jobs
         SET state = 'timed_out',
             ended_at = ?4,
             waited = ?5,
             waiting_since = NULL,
             answer_json = ?6,
             updated_at = ?7
         WHERE repo = ?1 AND pr = ?2 AND seq = ?3
           AND (answer_json IS NULL
                OR state != 'timed_out'
                OR ended_at IS NULL
                OR ended_at != ?4
                OR answer_json != ?6)"
    } else {
        "UPDATE jobs
         SET state = 'timed_out',
             ended_at = ?4,
             waited = ?5,
             waiting_since = NULL,
             answer_json = ?6,
             updated_at = ?7
         WHERE repo = ?1 AND pr = ?2 AND seq = ?3
           AND (answer_json IS NULL OR ended_at IS NULL OR ended_at > ?4)"
    };
    let changed = conn.execute(
        sql,
        params![
            repo.to_lowercase(),
            int(pr, "PR")?,
            int(seq, "seq")?,
            int(ended_at, "ended_at")?,
            int(waited, "waited")?,
            answer_json,
            int(now, "updated_at")?,
        ],
    )?;
    Ok(changed > 0)
}

/// Records `cancel_reason` if not already set (first reason asked stays).
pub(crate) fn cancel_once(
    conn: &Connection,
    repo: &str,
    pr: u64,
    seq: u64,
    reason: &str,
    now: u64,
) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE jobs
         SET cancel_reason = ?4, updated_at = ?5
         WHERE repo = ?1 AND pr = ?2 AND seq = ?3 AND cancel_reason IS NULL",
        params![
            repo.to_lowercase(),
            int(pr, "PR")?,
            int(seq, "seq")?,
            reason,
            int(now, "updated_at")?,
        ],
    )?;
    Ok(changed > 0)
}

/// Returns whether `cancel_reason` is already set for `(repo, pr, seq)`.
pub(crate) fn is_cancelled(conn: &Connection, repo: &str, pr: u64, seq: u64) -> Result<bool> {
    let cancelled: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM jobs WHERE repo = ?1 AND pr = ?2 AND seq = ?3 AND cancel_reason IS NOT NULL",
            params![repo.to_lowercase(), int(pr, "PR")?, int(seq, "seq")?],
            |r| r.get(0),
        )
        .optional()?;
    Ok(cancelled.is_some())
}

/// Marks a job's answer as posted to GitHub.
pub(crate) fn mark_posted(
    conn: &Connection,
    repo: &str,
    pr: u64,
    seq: u64,
    now: u64,
) -> Result<()> {
    conn.execute(
        "UPDATE jobs SET posted = 1, updated_at = ?4
         WHERE repo = ?1 AND pr = ?2 AND seq = ?3",
        params![
            repo.to_lowercase(),
            int(pr, "PR")?,
            int(seq, "seq")?,
            int(now, "updated_at")?,
        ],
    )?;
    Ok(())
}

/// Updates `log_tail` (capped at [`LOG_TAIL_MAX`]) on a job row.
pub(crate) fn update_log_tail(
    conn: &Connection,
    repo: &str,
    pr: u64,
    seq: u64,
    log_tail: &str,
    now: u64,
) -> Result<()> {
    let capped = cap_log_tail(log_tail.as_bytes());
    conn.execute(
        "UPDATE jobs SET log_tail = ?4, updated_at = ?5
         WHERE repo = ?1 AND pr = ?2 AND seq = ?3",
        params![
            repo.to_lowercase(),
            int(pr, "PR")?,
            int(seq, "seq")?,
            capped,
            int(now, "updated_at")?,
        ],
    )?;
    Ok(())
}

/// Clears `waiting_since` on a job whose worker process exited before writing
/// an answer (e.g. `SIGKILL` while waiting for a machine slot).
pub(crate) fn clear_waiting_if_unfinished(
    conn: &Connection,
    repo: &str,
    pr: u64,
    seq: u64,
    now: u64,
) -> Result<()> {
    conn.execute(
        "UPDATE jobs SET waiting_since = NULL, updated_at = ?4
         WHERE repo = ?1 AND pr = ?2 AND seq = ?3 AND answer_json IS NULL AND waiting_since IS NOT NULL",
        params![
            repo.to_lowercase(),
            int(pr, "PR")?,
            int(seq, "seq")?,
            int(now, "updated_at")?,
        ],
    )?;
    Ok(())
}

/// Returns `(pr, seq)` of every job in `repo` with no answer yet.
pub(crate) fn outstanding(conn: &Connection, repo: &str) -> Result<Vec<(u64, u64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT pr, seq FROM jobs WHERE repo = ?1 AND answer_json IS NULL ORDER BY pr ASC, seq ASC",
    )?;
    let mut rows = stmt.query([repo.to_lowercase()])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push((uint(row.get(0)?, "PR")?, uint(row.get(1)?, "seq")?));
    }
    Ok(out)
}

/// Whether `(repo, pr)` has any active/unfinished job (`ended_at IS NULL` or
/// `answer_json IS NULL`).
pub(crate) fn has_active_for_pr(conn: &Connection, repo: &str, pr: u64) -> Result<bool> {
    let active: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM jobs
             WHERE repo = ?1 AND pr = ?2 AND (ended_at IS NULL OR answer_json IS NULL)
             LIMIT 1",
            params![repo.to_lowercase(), int(pr, "PR")?],
            |r| r.get(0),
        )
        .optional()?;
    Ok(active.is_some())
}

/// Whether a [`crate::flow::jobs::Work`] entry in `Record.jobs` refers to the
/// `jobs` row `(repo, pr, seq)`.
pub(crate) fn work_matches_job(
    work: &crate::flow::jobs::Work,
    repo: &str,
    pr: u64,
    seq: u64,
) -> bool {
    let expected_id = format!("{pr}-{seq}");
    let expected_file = format!("{pr}-{seq}.job");
    work.job.id == expected_id
        || work.path.file_name().and_then(|n| n.to_str()) == Some(expected_file.as_str())
        || JobLoc::from_path(&work.path).is_some_and(|loc| {
            loc.repo.eq_ignore_ascii_case(repo) && loc.pr == pr && loc.seq == seq
        })
}

enum PrJobPolicy {
    NoRecord,
    SkipAll,
    Clean(Vec<crate::flow::jobs::Work>),
}

/// Deletes finished jobs with `ended_at <= cutoff` that have no live `.running`
/// worker lock and are not referenced by any open, uncleaned, unreadable, or
/// retained PR record. Never deletes active/unreaped jobs (`ended_at IS NULL`
/// or `answer_json IS NULL`). Uses `INDEX jobs_ended_at`.
pub(crate) fn prune(conn: &Connection, data: &Path, cutoff: u64) -> Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT repo, pr, seq
         FROM jobs
         WHERE ended_at IS NOT NULL
           AND answer_json IS NOT NULL
           AND ended_at <= ?1
           AND NOT EXISTS (
               SELECT 1 FROM pr_records
               WHERE pr_records.repo = jobs.repo
                 AND pr_records.pr = jobs.pr
                 AND pr_records.open = 1
           )
         ORDER BY repo ASC, pr ASC, seq ASC",
    )?;
    let mut rows = stmt.query([int(cutoff, "cutoff")?])?;
    let mut candidates = Vec::new();
    while let Some(row) = rows.next()? {
        candidates.push((
            row.get::<_, String>(0)?,
            uint(row.get(1)?, "PR")?,
            uint(row.get(2)?, "seq")?,
        ));
    }
    drop(rows);
    drop(stmt);

    let mut policy_cache = std::collections::BTreeMap::<(String, u64), PrJobPolicy>::new();
    let mut pruned = 0;
    for (repo, pr, seq) in candidates {
        let path = data
            .join("flow")
            .join(&repo)
            .join(format!("{pr}-{seq}.job"));
        if crate::flow::jobs::running_flock_held(&path) {
            continue;
        }
        let key = (repo.clone(), pr);
        let policy = policy_cache.entry(key).or_insert_with(|| {
            match super::records::load_json(conn, &repo, pr) {
                Ok(None) => PrJobPolicy::NoRecord,
                Ok(Some(raw)) => match super::records::parse_record(&repo, pr, &raw) {
                    Ok(rec) if rec.is_clean() => PrJobPolicy::Clean(rec.jobs),
                    _ => PrJobPolicy::SkipAll,
                },
                Err(_) => PrJobPolicy::SkipAll,
            }
        });
        match policy {
            PrJobPolicy::NoRecord => {}
            PrJobPolicy::SkipAll => continue,
            PrJobPolicy::Clean(works) => {
                if works.iter().any(|w| work_matches_job(w, &repo, pr, seq)) {
                    continue;
                }
            }
        }
        if delete(conn, &repo, pr, seq)? {
            crate::flow::jobs::reap_stale_running(&path);
            pruned += 1;
        }
    }
    Ok(pruned)
}

/// Lists job summaries filtered by optional `repo`, `pr`, and `state`.
pub(crate) fn list(
    conn: &Connection,
    repo: Option<&str>,
    pr: Option<u64>,
    state: Option<&str>,
) -> Result<Vec<JobSummary>> {
    let mut clauses = Vec::new();
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(repo) = repo {
        values.push(rusqlite::types::Value::Text(repo.to_lowercase()));
        clauses.push(format!("repo = ?{}", values.len()));
    }
    if let Some(pr) = pr {
        values.push(rusqlite::types::Value::Integer(int(pr, "PR")?));
        clauses.push(format!("pr = ?{}", values.len()));
    }
    if let Some(state) = state {
        values.push(rusqlite::types::Value::Text(state.to_owned()));
        clauses.push(format!("state = ?{}", values.len()));
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    let sql = format!("{SELECT_SUMMARY}{where_sql} ORDER BY started_at DESC, pr ASC, seq DESC");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(values))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(map_summary(row)?);
    }
    Ok(out)
}

/// Deletes a job row by `(repo, pr, seq)`.
pub(crate) fn delete(conn: &Connection, repo: &str, pr: u64, seq: u64) -> Result<bool> {
    let gone = conn.execute(
        "DELETE FROM jobs WHERE repo = ?1 AND pr = ?2 AND seq = ?3",
        params![repo.to_lowercase(), int(pr, "PR")?, int(seq, "seq")?],
    )?;
    Ok(gone > 0)
}
