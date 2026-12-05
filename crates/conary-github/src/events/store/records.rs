//! Per-PR flow records kept in `flow.db`'s `pr_records` table (schema v2).
//!
//! `Pass::run` loads only open PRs (`WHERE repo = ? AND open = 1`, plus any
//! explicitly requested PR) via `pr_records_repo_open`, avoiding closed-PR
//! scans. Closed PRs are automatically pruned after 14 days via
//! `pr_records_open_closed_at`.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use super::{FlowDbError, Result, int, jobs, uint};
use crate::flow::{Record, Stage};

/// Canonical string name for a [`Stage`], stored in `last_status_stage` and
/// `last_label_stage`.
pub(crate) fn stage_name(stage: Stage) -> &'static str {
    match stage {
        Stage::Review => "review",
        Stage::Fix => "fix",
        Stage::Ci => "ci",
        Stage::ProofSlot => "proofSlot",
        Stage::Proof => "proof",
        Stage::ReleaseAge => "releaseAge",
        Stage::Train => "train",
        Stage::Merge => "merge",
        Stage::Owner => "owner",
        Stage::Base => "base",
        Stage::None => "none",
    }
}

/// Summary row for `cn flow db records list`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PrRecordSummary {
    pub repo: String,
    pub pr: u64,
    pub open: bool,
    pub closed_at: Option<u64>,
    pub sequence: u64,
    pub last_pass_at: Option<u64>,
    pub last_status_head: Option<String>,
    pub last_status_settled: Option<bool>,
    pub last_status_stage: Option<String>,
    pub last_status_desc: Option<String>,
    pub last_label_stage: Option<String>,
    pub updated_at: u64,
}

/// Full row for `cn flow db records show` and unified `cn flow status`.
#[derive(Debug, Clone, Serialize)]
pub struct PrRecordDetail {
    #[serde(flatten)]
    pub summary: PrRecordSummary,
    pub record: serde_json::Value,
    pub decision: Option<serde_json::Value>,
}

/// Raw row loaded from `pr_records` for status inspection.
#[derive(Debug, Clone)]
pub(crate) struct RawRecordRow {
    pub summary: PrRecordSummary,
    pub record_json: String,
    pub decision_json: Option<String>,
}

fn map_summary(row: &rusqlite::Row<'_>) -> Result<PrRecordSummary> {
    let closed_at: Option<i64> = row.get(3)?;
    let last_pass_at: Option<i64> = row.get(5)?;
    let settled: Option<i64> = row.get(7)?;
    Ok(PrRecordSummary {
        repo: row.get(0)?,
        pr: uint(row.get(1)?, "PR")?,
        open: row.get::<_, i64>(2)? != 0,
        closed_at: closed_at.map(|v| uint(v, "closed_at")).transpose()?,
        sequence: uint(row.get(4)?, "sequence")?,
        last_pass_at: last_pass_at.map(|v| uint(v, "last_pass_at")).transpose()?,
        last_status_head: row.get(6)?,
        last_status_settled: settled.map(|v| v != 0),
        last_status_stage: row.get(8)?,
        last_status_desc: row.get(9)?,
        last_label_stage: row.get(10)?,
        updated_at: uint(row.get(11)?, "updated_at")?,
    })
}

/// Open PR numbers for `repo` (using `pr_records_repo_open`), plus `only` if
/// explicitly requested and present in `pr_records` (even when closed).
pub(crate) fn open_prs(conn: &Connection, repo: &str, only: Option<u64>) -> Result<Vec<u64>> {
    let repo = repo.to_lowercase();
    let mut stmt = conn
        .prepare_cached("SELECT pr FROM pr_records WHERE repo = ?1 AND open = 1 ORDER BY pr ASC")?;
    let mut rows = stmt.query([&repo])?;
    let mut prs = Vec::new();
    while let Some(row) = rows.next()? {
        prs.push(uint(row.get(0)?, "PR")?);
    }
    if let Some(pr) = only
        && !prs.contains(&pr)
    {
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM pr_records WHERE repo = ?1 AND pr = ?2",
                params![repo, int(pr, "PR")?],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            prs.push(pr);
            prs.sort_unstable();
        }
    }
    Ok(prs)
}

/// Every PR number stored for `repo`, open or closed, sorted ascending.
pub(crate) fn all_prs(conn: &Connection, repo: &str) -> Result<Vec<u64>> {
    let repo = repo.to_lowercase();
    let mut stmt =
        conn.prepare_cached("SELECT pr FROM pr_records WHERE repo = ?1 ORDER BY pr ASC")?;
    let mut rows = stmt.query([&repo])?;
    let mut prs = Vec::new();
    while let Some(row) = rows.next()? {
        prs.push(uint(row.get(0)?, "PR")?);
    }
    Ok(prs)
}

/// Loads raw `record_json` for `(repo, pr)`.
pub(crate) fn load_json(conn: &Connection, repo: &str, pr: u64) -> Result<Option<String>> {
    let repo = repo.to_lowercase();
    Ok(conn
        .query_row(
            "SELECT record_json FROM pr_records WHERE repo = ?1 AND pr = ?2",
            params![repo, int(pr, "PR")?],
            |r| r.get(0),
        )
        .optional()?)
}

/// Deserializes `(repo, pr)`'s raw `record_json`, failing closed with
/// [`FlowDbError::Refused`] if corrupt or missing required fields.
pub(crate) fn parse_record(repo: &str, pr: u64, raw: &str) -> Result<Record> {
    let mut record: Record = serde_json::from_str(raw)
        .map_err(|e| FlowDbError::Refused(format!("pr_records {repo}#{pr} doesn't read: {e}")))?;
    record.recover_capacity();
    Ok(record)
}

/// Loads and deserializes `(repo, pr)`'s [`Record`], if present.
pub(crate) fn load(conn: &Connection, repo: &str, pr: u64) -> Result<Option<Record>> {
    let Some(json) = load_json(conn, repo, pr)? else {
        return Ok(None);
    };
    Ok(Some(parse_record(repo, pr, &json)?))
}

/// Upserts `(repo, pr)`'s [`Record`]. A newly inserted row starts `open = 1`;
/// updating an existing row preserves `open`, `closed_at`, `last_pass_at`,
/// `last_status_*`, and `last_label_stage`.
pub(crate) fn save(
    conn: &Connection,
    repo: &str,
    pr: u64,
    record: &Record,
    now: u64,
) -> Result<()> {
    let repo = repo.to_lowercase();
    let record_json = serde_json::to_string(record)
        .map_err(|e| FlowDbError::Refused(format!("record doesn't serialize: {e}")))?;
    let decision_json = record
        .decision
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| FlowDbError::Refused(format!("decision doesn't serialize: {e}")))?;
    conn.execute(
        "INSERT INTO pr_records
             (repo, pr, open, closed_at, sequence, record_json, decision_json, updated_at)
         VALUES (?1, ?2, 1, NULL, ?3, ?4, ?5, ?6)
         ON CONFLICT (repo, pr) DO UPDATE SET
             sequence = excluded.sequence,
             record_json = excluded.record_json,
             decision_json = excluded.decision_json,
             updated_at = excluded.updated_at",
        params![
            repo,
            int(pr, "PR")?,
            int(record.sequence, "sequence")?,
            record_json,
            decision_json,
            int(now, "time")?,
        ],
    )?;
    Ok(())
}

/// Inserts or replaces an imported PR record with explicit `open`, `closed_at`,
/// and `last_pass_at`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn upsert_imported(
    conn: &Connection,
    repo: &str,
    pr: u64,
    open: bool,
    closed_at: Option<u64>,
    last_pass_at: Option<u64>,
    record: &Record,
    now: u64,
) -> Result<()> {
    let repo = repo.to_lowercase();
    let record_json = serde_json::to_string(record)
        .map_err(|e| FlowDbError::Refused(format!("record doesn't serialize: {e}")))?;
    let decision_json = record
        .decision
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| FlowDbError::Refused(format!("decision doesn't serialize: {e}")))?;
    conn.execute(
        "INSERT INTO pr_records
             (repo, pr, open, closed_at, sequence, record_json, decision_json, last_pass_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (repo, pr) DO UPDATE SET
             open = excluded.open,
             closed_at = excluded.closed_at,
             sequence = excluded.sequence,
             record_json = excluded.record_json,
             decision_json = excluded.decision_json,
             last_pass_at = COALESCE(excluded.last_pass_at, pr_records.last_pass_at),
             updated_at = excluded.updated_at",
        params![
            repo,
            int(pr, "PR")?,
            i64::from(open),
            closed_at.map(|v| int(v, "closed_at")).transpose()?,
            int(record.sequence, "sequence")?,
            record_json,
            decision_json,
            last_pass_at.map(|v| int(v, "last_pass_at")).transpose()?,
            int(now, "time")?,
        ],
    )?;
    Ok(())
}

/// Marks `(repo, pr)` open (`open = 1, closed_at = NULL`), if a row exists.
pub(crate) fn mark_open(conn: &Connection, repo: &str, pr: u64, now: u64) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE pr_records SET open = 1, closed_at = NULL, updated_at = ?3
         WHERE repo = ?1 AND pr = ?2 AND open = 0",
        params![repo.to_lowercase(), int(pr, "PR")?, int(now, "time")?],
    )?;
    Ok(changed > 0)
}

/// Marks `(repo, pr)` closed (`open = 0, closed_at = COALESCE(closed_at, ?)`).
pub(crate) fn mark_closed(
    conn: &Connection,
    repo: &str,
    pr: u64,
    closed_at: u64,
    now: u64,
) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE pr_records
         SET open = 0, closed_at = COALESCE(closed_at, ?3), updated_at = ?4
         WHERE repo = ?1 AND pr = ?2 AND open = 1",
        params![
            repo.to_lowercase(),
            int(pr, "PR")?,
            int(closed_at, "closed_at")?,
            int(now, "time")?,
        ],
    )?;
    Ok(changed > 0)
}

/// Records `last_pass_at` on `(repo, pr)`.
pub(crate) fn record_pass_at(
    conn: &Connection,
    repo: &str,
    pr: u64,
    pass_at: u64,
    now: u64,
) -> Result<()> {
    conn.execute(
        "UPDATE pr_records SET last_pass_at = ?3, updated_at = ?4 WHERE repo = ?1 AND pr = ?2",
        params![
            repo.to_lowercase(),
            int(pr, "PR")?,
            int(pass_at, "last_pass_at")?,
            int(now, "time")?,
        ],
    )?;
    Ok(())
}

/// Records the repository's last pass timestamp in `schema_meta`.
pub(crate) fn set_repo_last_pass_at(conn: &Connection, repo: &str, pass_at: u64) -> Result<()> {
    let key = format!("last_pass_at:{}", repo.to_lowercase());
    conn.execute(
        "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, pass_at.to_string()],
    )?;
    Ok(())
}

/// Reads the repository's last pass timestamp from `schema_meta`, falling back
/// to the newest `pr_records.last_pass_at` for `repo`.
pub(crate) fn repo_last_pass_at(conn: &Connection, repo: &str) -> Result<Option<u64>> {
    let repo = repo.to_lowercase();
    let key = format!("last_pass_at:{repo}");
    let meta: Option<String> = conn
        .query_row(
            "SELECT value FROM schema_meta WHERE key = ?1",
            [&key],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(at) = meta.and_then(|v| v.parse::<u64>().ok()) {
        return Ok(Some(at));
    }
    let max_at: Option<i64> = conn
        .query_row(
            "SELECT MAX(last_pass_at) FROM pr_records WHERE repo = ?1",
            [&repo],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    max_at.map(|v| uint(v, "last_pass_at")).transpose()
}

/// Records the last `review-settled` status observed or written for `(repo, pr)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_status(
    conn: &Connection,
    repo: &str,
    pr: u64,
    head: &str,
    settled: bool,
    stage: Option<Stage>,
    desc: &str,
    now: u64,
) -> Result<()> {
    let stage = stage.map(stage_name);
    let desc: String = desc.chars().take(140).collect();
    conn.execute(
        "UPDATE pr_records
         SET last_status_head = ?3,
             last_status_settled = ?4,
             last_status_stage = ?5,
             last_status_desc = ?6,
             updated_at = ?7
         WHERE repo = ?1 AND pr = ?2",
        params![
            repo.to_lowercase(),
            int(pr, "PR")?,
            head,
            i64::from(settled),
            stage,
            desc,
            int(now, "time")?,
        ],
    )?;
    Ok(())
}

/// Records the last stage label applied or confirmed on `(repo, pr)`.
pub(crate) fn record_label_stage(
    conn: &Connection,
    repo: &str,
    pr: u64,
    stage: Stage,
    now: u64,
) -> Result<()> {
    conn.execute(
        "UPDATE pr_records SET last_label_stage = ?3, updated_at = ?4
         WHERE repo = ?1 AND pr = ?2",
        params![
            repo.to_lowercase(),
            int(pr, "PR")?,
            stage_name(stage),
            int(now, "time")?,
        ],
    )?;
    Ok(())
}

/// Deletes closed, clean `pr_records` with `closed_at <= cutoff` that have no
/// active jobs, no live `.running` worker locks, and no remaining permissions,
/// cleanup, landing intents, or deferred dispatches. Corrupt records fail
/// closed and are skipped. Uses `INDEX pr_records_open_closed_at`.
pub(crate) fn prune(conn: &Connection, data: &Path, cutoff: u64) -> Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT repo, pr, record_json
         FROM pr_records
         WHERE open = 0
           AND closed_at IS NOT NULL
           AND closed_at <= ?1
           AND NOT EXISTS (
               SELECT 1 FROM jobs
               WHERE jobs.repo = pr_records.repo
                 AND jobs.pr = pr_records.pr
                 AND (jobs.ended_at IS NULL OR jobs.answer_json IS NULL)
           )
         ORDER BY repo ASC, pr ASC",
    )?;
    let mut rows = stmt.query([int(cutoff, "cutoff")?])?;
    let mut candidates = Vec::new();
    while let Some(row) = rows.next()? {
        candidates.push((
            row.get::<_, String>(0)?,
            uint(row.get(1)?, "PR")?,
            row.get::<_, String>(2)?,
        ));
    }
    drop(rows);
    drop(stmt);

    let mut pruned = 0;
    for (repo, pr, record_json) in candidates {
        let Ok(record) = parse_record(&repo, pr, &record_json) else {
            continue;
        };
        if !record.is_clean() {
            continue;
        }
        let mut job_paths: Vec<std::path::PathBuf> = jobs::for_pr(conn, &repo, pr)?
            .into_iter()
            .map(|job| {
                data.join("flow")
                    .join(&repo)
                    .join(format!("{}-{}.job", job.summary.pr, job.summary.seq))
            })
            .collect();
        for work in &record.jobs {
            if !job_paths.contains(&work.path) {
                job_paths.push(work.path.clone());
            }
        }
        if job_paths
            .iter()
            .any(|path| crate::flow::jobs::running_flock_held(path))
        {
            continue;
        }
        if delete(conn, &repo, pr)? {
            for path in &job_paths {
                crate::flow::jobs::reap_stale_running(path);
            }
            pruned += 1;
        }
    }
    Ok(pruned)
}

/// Lists PR record summaries, optionally filtered by `repo` and `open`.
pub(crate) fn list(
    conn: &Connection,
    repo: Option<&str>,
    include_closed: bool,
) -> Result<Vec<PrRecordSummary>> {
    let mut out = Vec::new();
    let base = "SELECT repo, pr, open, closed_at, sequence, last_pass_at,
                       last_status_head, last_status_settled, last_status_stage,
                       last_status_desc, last_label_stage, updated_at
                FROM pr_records";
    match (repo, include_closed) {
        (Some(repo), true) => {
            let mut stmt = conn.prepare(&format!("{base} WHERE repo = ?1 ORDER BY pr ASC"))?;
            let mut rows = stmt.query([repo.to_lowercase()])?;
            while let Some(row) = rows.next()? {
                out.push(map_summary(row)?);
            }
        }
        (Some(repo), false) => {
            let mut stmt = conn.prepare(&format!(
                "{base} WHERE repo = ?1 AND open = 1 ORDER BY pr ASC"
            ))?;
            let mut rows = stmt.query([repo.to_lowercase()])?;
            while let Some(row) = rows.next()? {
                out.push(map_summary(row)?);
            }
        }
        (None, true) => {
            let mut stmt = conn.prepare(&format!("{base} ORDER BY repo ASC, pr ASC"))?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                out.push(map_summary(row)?);
            }
        }
        (None, false) => {
            let mut stmt =
                conn.prepare(&format!("{base} WHERE open = 1 ORDER BY repo ASC, pr ASC"))?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                out.push(map_summary(row)?);
            }
        }
    }
    Ok(out)
}

/// Loads raw rows for `repo` (either all open PRs, or one specific `pr` whether
/// open or closed). Used by `cn flow status` and `export-legacy`.
pub(crate) fn load_rows(
    conn: &Connection,
    repo: &str,
    pr: Option<u64>,
) -> Result<Vec<RawRecordRow>> {
    let repo = repo.to_lowercase();
    let sql = if pr.is_some() {
        "SELECT repo, pr, open, closed_at, sequence, last_pass_at,
                last_status_head, last_status_settled, last_status_stage,
                last_status_desc, last_label_stage, updated_at,
                record_json, decision_json
         FROM pr_records
         WHERE repo = ?1 AND pr = ?2"
    } else {
        "SELECT repo, pr, open, closed_at, sequence, last_pass_at,
                last_status_head, last_status_settled, last_status_stage,
                last_status_desc, last_label_stage, updated_at,
                record_json, decision_json
         FROM pr_records
         WHERE repo = ?1 AND open = 1
         ORDER BY pr ASC"
    };
    let mut stmt = conn.prepare(sql)?;
    let mut rows = if let Some(pr) = pr {
        stmt.query(params![repo, int(pr, "PR")?])?
    } else {
        stmt.query([repo])?
    };
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(RawRecordRow {
            summary: map_summary(row)?,
            record_json: row.get(12)?,
            decision_json: row.get(13)?,
        });
    }
    Ok(out)
}

/// Loads every open PR record across all repositories, for `export-legacy`.
pub(crate) fn load_all_open(conn: &Connection) -> Result<Vec<(String, u64, String)>> {
    let mut stmt = conn.prepare(
        "SELECT repo, pr, record_json FROM pr_records WHERE open = 1 ORDER BY repo ASC, pr ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push((row.get(0)?, uint(row.get(1)?, "PR")?, row.get(2)?));
    }
    Ok(out)
}

/// Loads one full PR record detail for `cn flow db records show`.
pub(crate) fn show(conn: &Connection, repo: &str, pr: u64) -> Result<Option<PrRecordDetail>> {
    let Some(raw) = load_rows(conn, repo, Some(pr))?.into_iter().next() else {
        return Ok(None);
    };
    let record: serde_json::Value = serde_json::from_str(&raw.record_json)
        .map_err(|e| FlowDbError::Refused(format!("pr_records {repo}#{pr} doesn't read: {e}")))?;
    let decision = raw
        .decision_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| FlowDbError::Refused(format!("decision for {repo}#{pr} doesn't read: {e}")))?;
    Ok(Some(PrRecordDetail {
        summary: raw.summary,
        record,
        decision,
    }))
}

/// Deletes `(repo, pr)` from `pr_records`. Returns `true` if a row was deleted.
pub(crate) fn delete(conn: &Connection, repo: &str, pr: u64) -> Result<bool> {
    let gone = conn.execute(
        "DELETE FROM pr_records WHERE repo = ?1 AND pr = ?2",
        params![repo.to_lowercase(), int(pr, "PR")?],
    )?;
    Ok(gone > 0)
}
