//! Worker execution for DB-backed (`flow.db`) and standalone file-backed jobs.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use conary_core::plugin::{self, Limits, Plugin};
use rusqlite::TransactionBehavior;

use super::super::persist::{self, Result};
use super::{
    Completion, DEADLINE, Invocation, Outcome, Wait, ceil_secs, completion_timing, now,
    running_create,
};
use crate::events::store::{self, jobs as job_store};

/// Guard that unlocks an ephemeral `.running` lock file on drop, and removes
/// it only once the worker has persisted a terminal answer in `flow.db`.
struct RunningGuard {
    handle: Option<(std::fs::File, PathBuf)>,
    finished: bool,
}

impl RunningGuard {
    fn none() -> Self {
        Self {
            handle: None,
            finished: false,
        }
    }

    fn owned(file: std::fs::File, path: PathBuf) -> Self {
        Self {
            handle: Some((file, path)),
            finished: false,
        }
    }

    fn mark_finished(&mut self) {
        self.finished = true;
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        if let Some((file, path)) = self.handle.take() {
            let _ = file.unlock();
            if self.finished {
                let _ = std::fs::remove_file(path);
            }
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

pub(super) fn run_db(loc: &job_store::JobLoc, path: &Path) -> Result<()> {
    let running_path = path.with_extension("running");
    // If launched by `Process::launch`, stdin already holds the exclusive
    // flock on `.running` and the launcher's reaper removes it on exit.
    // Otherwise (direct CLI/test invocation), acquire an ephemeral `.running`
    // flock here and remove it on exit so zero files linger.
    let mut running_guard = match (
        conary_core::private::stdin_identity(),
        conary_core::private::identity(&running_path),
    ) {
        (Some(stdin_id), Some(run_id)) if stdin_id == run_id => RunningGuard::none(),
        _ => {
            if let Some(parent) = running_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let file = running_create(path)?;
            file.try_lock()?;
            RunningGuard::owned(file, running_path)
        }
    };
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
    let cancel_conn = store::connect_existing_rw(&loc.data)?;
    let mut last_cancel_check = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let mut cached_cancelled = false;
    let mut check_cancelled = || -> bool {
        if cached_cancelled {
            return true;
        }
        if last_cancel_check.elapsed() < Duration::from_millis(50) {
            return false;
        }
        last_cancel_check = Instant::now();
        cached_cancelled =
            job_store::is_cancelled(&cancel_conn, &loc.repo, loc.pr, loc.seq).unwrap_or(false);
        cached_cancelled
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
        let plugin = Plugin::describe_with_cancel(
            &invocation.executable,
            limits,
            Some(plugin::Cancel::Check(&mut check_cancelled)),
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
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    job_store::complete_once(
        &tx,
        &loc.repo,
        loc.pr,
        loc.seq,
        state,
        at,
        waited,
        &answer_json,
        now(),
    )?;
    tx.commit()?;
    running_guard.mark_finished();
    Ok(())
}

/// Standalone file-based worker execution (used when invoked outside a
/// `flow.db` data directory).
pub(super) fn run_file(path: &Path) -> Result<()> {
    let _lock = persist::LocalLock::take(&path.with_extension("lock"))?;
    if path.with_extension("answer").exists() {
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
    )
}
