//! Worker execution for DB-backed (`flow.db`) and standalone file-backed jobs.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use conary_core::plugin::{self, Limits, Plugin};
use rusqlite::TransactionBehavior;

use super::super::persist::{self, Result};
use super::{
    Completion, DEADLINE, Invocation, Outcome, Wait, ceil_secs, completion_timing, merge_log_tails,
    now, read_log_tail, running_create,
};
use crate::events::store::{self, jobs as job_store};

/// Minimum interval between cancellation polls on a DB-backed job worker.
const CANCEL_POLL_INITIAL: Duration = Duration::from_millis(250);
/// Maximum interval between cancellation polls after exponential backoff.
const CANCEL_POLL_MAX: Duration = Duration::from_secs(2);

/// Rate-limited, exponentially backed-off cancellation poller.
struct CancelPoll {
    last_check: Option<Instant>,
    interval: Duration,
    cancelled: bool,
}

impl CancelPoll {
    fn new() -> Self {
        Self {
            last_check: None,
            interval: CANCEL_POLL_INITIAL,
            cancelled: false,
        }
    }

    fn check_at(&mut self, now: Instant, query: impl FnOnce() -> bool) -> bool {
        if self.cancelled {
            return true;
        }
        if let Some(last) = self.last_check
            && now.saturating_duration_since(last) < self.interval
        {
            return false;
        }
        let had_prior = self.last_check.is_some();
        self.last_check = Some(now);
        if query() {
            self.cancelled = true;
            return true;
        }
        if had_prior {
            self.interval = self.interval.saturating_mul(2).min(CANCEL_POLL_MAX);
        }
        false
    }
}

/// How this worker holds the ephemeral `.running` lock file.
enum RunningLock {
    /// Inherited on stdin from `Process::launch` (flock held on stdin fd).
    Inherited { path: PathBuf, id: (u64, u64) },
    /// Acquired directly by this worker process.
    Owned { file: std::fs::File, path: PathBuf },
}

/// Guard that unlocks an ephemeral `.running` lock file on drop, and removes
/// it while still holding the flock once the worker has persisted a terminal
/// answer (`answer_json IS NOT NULL` in `flow.db`, or `.answer` on disk).
struct RunningGuard {
    lock: Option<RunningLock>,
    finished: bool,
}

impl RunningGuard {
    fn none() -> Self {
        Self {
            lock: None,
            finished: false,
        }
    }

    fn inherited(path: PathBuf, id: (u64, u64)) -> Self {
        Self {
            lock: Some(RunningLock::Inherited { path, id }),
            finished: false,
        }
    }

    fn owned(file: std::fs::File, path: PathBuf) -> Self {
        Self {
            lock: Some(RunningLock::Owned { file, path }),
            finished: false,
        }
    }

    fn mark_finished(&mut self) {
        self.finished = true;
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        match self.lock.take() {
            Some(RunningLock::Owned { file, path }) => {
                // Unlink before releasing the flock so a concurrent launcher
                // cannot race with removal.
                if self.finished {
                    let _ = std::fs::remove_file(path);
                }
                let _ = file.unlock();
            }
            Some(RunningLock::Inherited { path, id }) => {
                // Stdin still holds the flock on inode `id`; verify `path`
                // still names that exact inode before unlinking so a
                // replacement file is never removed.
                if self.finished && conary_core::private::identity(&path) == Some(id) {
                    let _ = std::fs::remove_file(path);
                }
            }
            None => {}
        }
    }
}

/// Guard that removes an ephemeral `.waiting` plugin marker on drop.
struct MarkerGuard(PathBuf);

impl Drop for MarkerGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Collects the worker's captured log tail from (a) its own readable stderr
/// tempfile when launched by `Process::launch`, (b) the unnamed `plugin_log`
/// tempfile capturing plugin child stderr, and (c) an optional worker error
/// message, merged and capped at [`job_store::LOG_TAIL_MAX`].
fn collect_worker_log_tail(plugin_log: &mut std::fs::File, error: Option<&str>) -> String {
    let mut combined = conary_core::private::stderr_tail(job_store::LOG_TAIL_MAX)
        .map(|bytes| job_store::cap_log_tail(&bytes))
        .unwrap_or_default();
    let plugin_tail = read_log_tail(plugin_log);
    if !plugin_tail.is_empty() {
        combined = merge_log_tails(Some(&combined), &plugin_tail);
    }
    if let Some(err) = error.filter(|e| !e.is_empty()) {
        combined = merge_log_tails(Some(&combined), err);
    }
    combined
}

pub(super) fn run_db(loc: &job_store::JobLoc, path: &Path) -> Result<()> {
    let running_path = path.with_extension("running");
    // If launched by `Process::launch`, stdin already holds the exclusive
    // flock on `.running`; unlink it after committing a terminal answer so
    // one-shot passes (`cn flow pass`) that exit early leave no stale lock.
    // Otherwise (direct CLI/test invocation), acquire an ephemeral `.running`
    // flock here and unlink it on terminal answer.
    let mut running_guard = match (
        conary_core::private::stdin_identity(),
        conary_core::private::identity(&running_path),
    ) {
        (Some(stdin_id), Some(run_id)) if stdin_id == run_id => {
            RunningGuard::inherited(running_path, stdin_id)
        }
        _ => {
            if let Some(parent) = running_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let file = running_create(path)?;
            file.try_lock()?;
            RunningGuard::owned(file, running_path)
        }
    };
    let mut plugin_log = tempfile::tempfile()?;
    let outcome = run_db_inner(loc, path, &mut plugin_log, &mut running_guard);
    if let Err(ref err) = outcome {
        let log_tail = collect_worker_log_tail(&mut plugin_log, Some(&err.to_string()));
        if let Ok(mut conn) = store::connect_existing_rw(&loc.data)
            && let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate)
        {
            let ts = now();
            if !log_tail.is_empty() {
                let prev = job_store::load(&tx, &loc.repo, loc.pr, loc.seq)
                    .ok()
                    .flatten()
                    .and_then(|r| r.log_tail);
                let merged = merge_log_tails(prev.as_deref(), &log_tail);
                let _ = job_store::update_log_tail(&tx, &loc.repo, loc.pr, loc.seq, &merged, ts);
            }
            let _ = job_store::clear_waiting_if_unfinished(&tx, &loc.repo, loc.pr, loc.seq, ts);
            let _ = tx.commit();
        }
    }
    outcome
}

fn run_db_inner(
    loc: &job_store::JobLoc,
    path: &Path,
    plugin_log: &mut std::fs::File,
    running_guard: &mut RunningGuard,
) -> Result<()> {
    let mut conn = store::connect_existing_rw(&loc.data)?;
    let Some(row) = job_store::load(&conn, &loc.repo, loc.pr, loc.seq)? else {
        return Err(format!("job {} not found in flow.db", loc.job_id()).into());
    };
    if row.answer_json.is_some() {
        running_guard.mark_finished();
        return Ok(());
    }
    let invocation: Invocation = serde_json::from_str(&row.request_json)?;
    let marker = path.with_extension("waiting");
    let _marker_guard = MarkerGuard(marker.clone());
    let mut total_waited = Duration::ZERO;
    let (cancel_conn, _) = store::connect_readonly(&loc.data)?
        .ok_or_else(|| format!("flow.db missing while running job {}", loc.job_id()))?;
    let mut cancel_poll = CancelPoll::new();
    let mut check_cancelled = || -> bool {
        cancel_poll.check_at(Instant::now(), || {
            job_store::is_cancelled(&cancel_conn, &loc.repo, loc.pr, loc.seq).unwrap_or(false)
        })
    };

    let result = (|| {
        let remaining = invocation.deadline.saturating_sub(now());
        if remaining == 0 {
            return Err(plugin::EXCEEDED_DEADLINE.into());
        }
        let limits = Limits {
            deadline: Duration::from_secs(remaining),
            response_bytes: invocation.response_bytes,
        };
        let plugin_stderr = plugin_log
            .try_clone()
            .map_err(|e| format!("failed to clone plugin log handle: {e}"))?;
        let plugin = Plugin::describe_with_stderr(
            &invocation.executable,
            limits,
            Some(plugin::Cancel::Check(&mut check_cancelled)),
            Some(plugin_stderr),
        )
        .map_err(|e| e.to_string())?;
        let remaining = invocation.deadline.saturating_sub(now());
        if remaining == 0 {
            return Err(plugin::EXCEEDED_DEADLINE.into());
        }
        let plugin = plugin.with_deadline(Duration::from_secs(remaining));
        let Some(cap) = invocation.wait_cap else {
            return plugin
                .call_with_cancel(
                    invocation.task,
                    invocation.choice,
                    plugin::Context::Fresh,
                    Some(plugin::Cancel::Check(&mut check_cancelled)),
                    None,
                )
                .map_err(|e| e.to_string());
        };
        let mut on_change =
            |waiting: bool, waited: Duration| -> std::result::Result<(), plugin::Failure> {
                total_waited = waited;
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| plugin::Failure(format!("failed to persist wait state: {e}")))?;
                job_store::update_wait(
                    &tx,
                    &loc.repo,
                    loc.pr,
                    loc.seq,
                    ceil_secs(waited),
                    waiting.then(now),
                    now(),
                )
                .map_err(|e| plugin::Failure(format!("failed to persist wait state: {e}")))?;
                tx.commit()
                    .map_err(|e| plugin::Failure(format!("failed to persist wait state: {e}")))
            };
        let mut watch = plugin::WaitWatch {
            marker: &marker,
            cap: Duration::from_secs(cap),
            on_change: &mut on_change,
        };
        plugin
            .call_with_cancel(
                invocation.task,
                invocation.choice,
                plugin::Context::Fresh,
                Some(plugin::Cancel::Check(&mut check_cancelled)),
                Some(&mut watch),
            )
            .map_err(|e| e.to_string())
    })();

    let cancel_reason =
        job_store::load(&conn, &loc.repo, loc.pr, loc.seq)?.and_then(|r| r.summary.cancel_reason);
    let outcome = match &result {
        Ok(_) => Outcome::Ok,
        Err(why) if why == plugin::EXCEEDED_WAIT => Outcome::WaitRanOut,
        Err(why)
            if why == plugin::EXCEEDED_DEADLINE || cancel_reason.as_deref() == Some("deadline") =>
        {
            Outcome::TimedOut
        }
        Err(_) => Outcome::Failed,
    };
    let (at, waited) = completion_timing(
        total_waited,
        now(),
        invocation.deadline,
        invocation.wait_cap.unwrap_or(0),
        outcome,
    );
    let state = if cancel_reason.as_deref().is_some_and(|r| r != "deadline") {
        "cancelled"
    } else if result.is_ok() {
        "done"
    } else if matches!(outcome, Outcome::TimedOut | Outcome::WaitRanOut) {
        "timed_out"
    } else {
        "failed"
    };
    let answer_json = serde_json::to_string(&Completion {
        at,
        waited,
        result: Some(result),
    })?;
    let log_tail = collect_worker_log_tail(plugin_log, None);
    let ts = now();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !log_tail.is_empty() {
        let prev = job_store::load(&tx, &loc.repo, loc.pr, loc.seq)
            .ok()
            .flatten()
            .and_then(|r| r.log_tail);
        let merged = merge_log_tails(prev.as_deref(), &log_tail);
        job_store::update_log_tail(&tx, &loc.repo, loc.pr, loc.seq, &merged, ts)?;
    }
    job_store::complete_once(
        &tx,
        &loc.repo,
        loc.pr,
        loc.seq,
        state,
        at,
        waited,
        &answer_json,
        ts,
    )?;
    tx.commit()?;
    running_guard.mark_finished();
    Ok(())
}

/// Standalone file-based worker execution (used when invoked outside a
/// `flow.db` data directory).
pub(super) fn run_file(path: &Path) -> Result<()> {
    let running_path = path.with_extension("running");
    let mut running_guard = match (
        conary_core::private::stdin_identity(),
        conary_core::private::identity(&running_path),
    ) {
        (Some(stdin_id), Some(run_id)) if stdin_id == run_id => {
            RunningGuard::inherited(running_path, stdin_id)
        }
        _ => RunningGuard::none(),
    };
    let _lock = persist::LocalLock::take(&path.with_extension("lock"))?;
    if path.with_extension("answer").exists() {
        running_guard.mark_finished();
        return Ok(());
    }
    let invocation: Invocation = serde_json::from_slice(&std::fs::read(path)?)?;
    let wait_file = path.with_extension("wait");
    let marker = path.with_extension("waiting");
    let _marker_guard = MarkerGuard(marker.clone());
    let mut total_waited = Duration::ZERO;
    let result = (|| {
        let remaining = invocation.deadline.saturating_sub(now());
        if remaining == 0 {
            return Err(plugin::EXCEEDED_DEADLINE.into());
        }
        let limits = Limits {
            deadline: Duration::from_secs(remaining),
            response_bytes: invocation.response_bytes,
        };
        let plugin = Plugin::describe_cancellable(
            &invocation.executable,
            limits,
            Some(&path.with_extension("cancel")),
        )
        .map_err(|e| e.to_string())?;
        let remaining = invocation.deadline.saturating_sub(now());
        if remaining == 0 {
            return Err(plugin::EXCEEDED_DEADLINE.into());
        }
        // Describe and call share an absolute deadline.
        let plugin = plugin.with_deadline(Duration::from_secs(remaining));
        let cancel = path.with_extension("cancel");
        // Work offered no wait gets no marker: its deadline never pauses.
        let Some(cap) = invocation.wait_cap else {
            return plugin
                .call_with(
                    invocation.task,
                    invocation.choice,
                    plugin::Context::Fresh,
                    Some(&cancel),
                )
                .map_err(|e| e.to_string());
        };
        let mut on_change =
            |waiting: bool, waited: Duration| -> std::result::Result<(), plugin::Failure> {
                total_waited = waited;
                let state = Wait {
                    // Round fractional waited time up so `collect` and
                    // `wake_deadline` never cut a still-valid worker short.
                    waited: ceil_secs(waited),
                    waiting_since: waiting.then(now),
                };
                persist::save(&wait_file, &state)
                    .map_err(|e| plugin::Failure(format!("failed to persist wait state: {e}")))
            };
        let mut watch = plugin::WaitWatch {
            marker: &marker,
            cap: Duration::from_secs(cap),
            on_change: &mut on_change,
        };
        plugin
            .call_watched(
                invocation.task,
                invocation.choice,
                plugin::Context::Fresh,
                Some(&cancel),
                Some(&mut watch),
            )
            .map_err(|e| e.to_string())
    })();
    let outcome = match &result {
        Ok(_) => Outcome::Ok,
        Err(why) if why == plugin::EXCEEDED_WAIT => Outcome::WaitRanOut,
        Err(why)
            if why == plugin::EXCEEDED_DEADLINE
                || std::fs::read(path.with_extension("cancel")).is_ok_and(|m| m == DEADLINE) =>
        {
            Outcome::TimedOut
        }
        Err(_) => Outcome::Failed,
    };
    let (at, waited) = completion_timing(
        total_waited,
        now(),
        invocation.deadline,
        invocation.wait_cap.unwrap_or(0),
        outcome,
    );
    persist::save_once(
        &path.with_extension("answer"),
        &Completion {
            at,
            waited,
            result: Some(result),
        },
    )?;
    running_guard.mark_finished();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_poll_backs_off_exponentially_and_caches_true() {
        let mut poll = CancelPoll::new();
        let t0 = Instant::now();
        let mut queries = 0usize;

        // First call queries immediately.
        assert!(!poll.check_at(t0, || {
            queries += 1;
            false
        }));
        assert_eq!(queries, 1);

        // Within initial 250ms interval, no query runs.
        assert!(!poll.check_at(t0 + Duration::from_millis(249), || {
            queries += 1;
            false
        }));
        assert_eq!(queries, 1);

        // At 250ms, second query runs and interval doubles to 500ms.
        let t1 = t0 + Duration::from_millis(250);
        assert!(!poll.check_at(t1, || {
            queries += 1;
            false
        }));
        assert_eq!(queries, 2);

        // Within 500ms, skipped; at 500ms, third query runs and interval doubles to 1s.
        assert!(!poll.check_at(t1 + Duration::from_millis(499), || {
            queries += 1;
            false
        }));
        assert_eq!(queries, 2);
        let t2 = t1 + Duration::from_millis(500);
        assert!(!poll.check_at(t2, || {
            queries += 1;
            false
        }));
        assert_eq!(queries, 3);

        // Interval doubles to 2s and caps at CANCEL_POLL_MAX (2s).
        let t3 = t2 + Duration::from_secs(1);
        assert!(!poll.check_at(t3, || {
            queries += 1;
            false
        }));
        assert_eq!(queries, 4);
        assert!(!poll.check_at(t3 + Duration::from_millis(1999), || {
            queries += 1;
            false
        }));
        assert_eq!(queries, 4);

        // Next check at 2s observes cancellation and caches `true`.
        let t4 = t3 + Duration::from_secs(2);
        assert!(poll.check_at(t4, || {
            queries += 1;
            true
        }));
        assert_eq!(queries, 5);
        assert!(poll.check_at(t4 + Duration::from_secs(60), || {
            queries += 1;
            false
        }));
        assert_eq!(queries, 5);
    }

    #[test]
    fn readonly_cancel_connection_observes_cancel_without_write_access() {
        let dir = tempfile::tempdir().unwrap();
        let rw = store::connect(dir.path(), store::Open::Create).unwrap();
        let req = r#"{"executable":"/bin/true","task":{"kind":"describe"},"choice":null,"deadline":0,"response_bytes":65536}"#;
        job_store::upsert(
            &rw,
            &job_store::NewJob {
                repo: "o/r",
                pr: 7,
                seq: 1,
                purpose: "proof",
                state: "running",
                started_at: 1,
                ended_at: None,
                deadline: 100,
                wait_cap: None,
                waited: 0,
                waiting_since: None,
                posted: false,
                request_json: req,
                answer_json: None,
                cancel_reason: None,
                log_tail: None,
                updated_at: 1,
            },
        )
        .unwrap();

        let (ro, _) = store::connect_readonly(dir.path()).unwrap().unwrap();
        assert!(!job_store::is_cancelled(&ro, "o/r", 7, 1).unwrap());
        // The readonly connection refuses writes.
        assert!(
            ro.execute("UPDATE jobs SET cancel_reason = 'bad'", [])
                .is_err()
        );

        assert!(job_store::cancel_once(&rw, "o/r", 7, 1, "paused", 2).unwrap());
        assert!(job_store::is_cancelled(&ro, "o/r", 7, 1).unwrap());
    }
}
