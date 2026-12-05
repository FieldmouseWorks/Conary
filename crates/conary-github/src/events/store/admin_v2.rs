//! Audited `cn flow db` CRUD operations for schema v2 `pr_records` and `jobs`.

use rusqlite::TransactionBehavior;

use super::admin::{FlowDb, Why, audit, current, current_flow};
use super::jobs::{self, JobDetail, JobSummary};
use super::legacy::EVENTS;
use super::mailbox;
use super::records::{self, PrRecordDetail, PrRecordSummary};
use super::{FlowDbError, Result, give_back};

impl FlowDb {
    /// Lists PR records, open only by default or all when `include_closed`.
    pub fn list_records(
        &self,
        repo: Option<&str>,
        include_closed: bool,
    ) -> Result<Vec<PrRecordSummary>> {
        records::list(&self.conn, repo, include_closed)
    }

    /// Shows one PR record in full; refuses when not present.
    pub fn show_record(&self, repo: &str, pr: u64) -> Result<PrRecordDetail> {
        records::show(&self.conn, repo, pr)?.ok_or_else(|| {
            FlowDbError::Refused(format!(
                "no PR record for {}#{pr} in flow.db",
                repo.to_lowercase()
            ))
        })
    }

    /// Reopens a closed PR record (`open = 1, closed_at = NULL`) and marks its
    /// repository pending in `mailbox_repos` so an idle `conaryd` wakes and
    /// visits it immediately. Refuses if missing, already open, unreadable, or
    /// legacy mailbox/flow files are waiting to be imported.
    pub fn reopen_record(&mut self, repo: &str, pr: u64, why: &Why) -> Result<()> {
        let repo = repo.to_lowercase();
        let now = crate::flow::jobs::now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        current(&self.data, EVENTS)?;
        current_flow(&self.data)?;
        let Some(raw) = records::load_rows(&tx, &repo, Some(pr))?.into_iter().next() else {
            return Err(FlowDbError::Refused(format!(
                "no PR record for {repo}#{pr} in flow.db"
            )));
        };
        if raw.summary.open {
            return Err(FlowDbError::Refused(format!(
                "{repo}#{pr} is already open in flow.db"
            )));
        }
        let _ = records::parse_record(&repo, pr, &raw.record_json)?;
        records::mark_open(&tx, &repo, pr, now)?;
        mailbox::kick(&tx, &repo)?;
        audit(&tx, now, why, "reopen-record", &format!("{repo}#{pr}"))?;
        tx.commit()?;
        self.wake();
        Ok(())
    }

    /// Deletes a closed, clean PR record. Refuses if missing, still open,
    /// unreadable, still holding granted permissions or pending cleanup /
    /// landing / dispatch state, if any active job exists for the PR (in
    /// `jobs` or holding a live `.running` flock), or if legacy flow files
    /// wait to be imported.
    pub fn delete_record(&mut self, repo: &str, pr: u64, why: &Why) -> Result<()> {
        let repo = repo.to_lowercase();
        let now = crate::flow::jobs::now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        current_flow(&self.data)?;
        let Some(raw) = records::load_rows(&tx, &repo, Some(pr))?.into_iter().next() else {
            return Err(FlowDbError::Refused(format!(
                "no PR record for {repo}#{pr} in flow.db"
            )));
        };
        if jobs::has_active_for_pr(&tx, &repo, pr)? {
            return Err(FlowDbError::Refused(format!(
                "{repo}#{pr} still has an active job: cancel or wait for it first"
            )));
        }
        let mut reap_paths = Vec::new();
        for job in jobs::for_pr(&tx, &repo, pr)? {
            let path = self
                .data
                .join("flow")
                .join(&repo)
                .join(format!("{}-{}.job", job.summary.pr, job.summary.seq));
            if crate::flow::jobs::running_flock_held(&path) {
                return Err(FlowDbError::Refused(format!(
                    "{repo}#{pr} has a live worker holding .running for {}",
                    job.summary.job_id
                )));
            }
            reap_paths.push(path);
        }
        let record = records::parse_record(&repo, pr, &raw.record_json)?;
        if let Some(reason) = record.uncleaned_reason() {
            return Err(FlowDbError::Refused(format!(
                "{repo}#{pr} cannot be deleted while {reason}"
            )));
        }
        if raw.summary.open {
            return Err(FlowDbError::Refused(format!(
                "{repo}#{pr} is still open in flow.db: wait for it to close and finish cleanup first"
            )));
        }
        for work in &record.jobs {
            if crate::flow::jobs::running_flock_held(&work.path) {
                return Err(FlowDbError::Refused(format!(
                    "{repo}#{pr} has a live worker holding .running for {}",
                    work.job.id
                )));
            }
            if !reap_paths.contains(&work.path) {
                reap_paths.push(work.path.clone());
            }
        }
        records::delete(&tx, &repo, pr)?;
        audit(&tx, now, why, "delete-record", &format!("{repo}#{pr}"))?;
        tx.commit()?;
        for path in &reap_paths {
            crate::flow::jobs::reap_stale_running(path);
        }
        give_back(&self.conn)?;
        Ok(())
    }

    /// Prunes closed, clean `pr_records` older than `older_than_days` days that
    /// have no active jobs or live `.running` locks. Never prunes open,
    /// uncleaned, or unreadable PRs.
    pub fn prune_records(&mut self, older_than_days: u64, why: &Why) -> Result<usize> {
        let now = crate::flow::jobs::now();
        let cutoff = now.saturating_sub(older_than_days.saturating_mul(86_400));
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        current_flow(&self.data)?;
        let gone = records::prune(&tx, &self.data, cutoff)?;
        audit(
            &tx,
            now,
            why,
            "prune-records",
            &format!("{gone} closed records older than {older_than_days}d"),
        )?;
        tx.commit()?;
        if gone > 0 {
            give_back(&self.conn)?;
        }
        Ok(gone)
    }

    /// Lists job summaries filtered by optional `repo`, `pr`, and `state`.
    pub fn list_jobs(
        &self,
        repo: Option<&str>,
        pr: Option<u64>,
        state: Option<&str>,
    ) -> Result<Vec<JobSummary>> {
        jobs::list(&self.conn, repo, pr, state)
    }

    /// Shows one job in full by `job_id` (`owner/repo#pr-seq`). Refuses if the
    /// id is malformed or not found.
    pub fn show_job(&self, job_id: &str) -> Result<JobDetail> {
        let Some(row) = jobs::load_by_id(&self.conn, job_id)? else {
            return Err(FlowDbError::Refused(format!(
                "no job {job_id} in flow.db (expected OWNER/REPO#PR-SEQ)"
            )));
        };
        let path = self
            .data
            .join("flow")
            .join(&row.summary.repo)
            .join(format!("{}-{}.job", row.summary.pr, row.summary.seq));
        let alive = crate::flow::jobs::running_flock_held(&path);
        let request: serde_json::Value = serde_json::from_str(&row.request_json)
            .map_err(|e| FlowDbError::Refused(format!("job {job_id} request doesn't read: {e}")))?;
        let answer = row
            .answer_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| FlowDbError::Refused(format!("job {job_id} answer doesn't read: {e}")))?;
        Ok(JobDetail {
            summary: row.summary,
            alive,
            request,
            answer,
            log_tail: row.log_tail,
        })
    }

    /// Requests cancellation of an active job (`cancel_reason = 'operator'`)
    /// and marks its repository pending in `mailbox_repos` so `conaryd` wakes
    /// and observes the stop even if the worker already died. Refuses if
    /// missing, already answered/ended, already cancelled, or legacy
    /// mailbox/flow files wait to be imported.
    pub fn cancel_job(&mut self, job_id: &str, why: &Why) -> Result<()> {
        let now = crate::flow::jobs::now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        current(&self.data, EVENTS)?;
        current_flow(&self.data)?;
        let Some(row) = jobs::load_by_id(&tx, job_id)? else {
            return Err(FlowDbError::Refused(format!(
                "no job {job_id} in flow.db (expected OWNER/REPO#PR-SEQ)"
            )));
        };
        if row.answer_json.is_some() || row.summary.ended_at.is_some() {
            return Err(FlowDbError::Refused(format!(
                "job {} already ended ({})",
                row.summary.job_id, row.summary.state
            )));
        }
        if let Some(reason) = &row.summary.cancel_reason {
            return Err(FlowDbError::Refused(format!(
                "job {} is already cancelled ({reason})",
                row.summary.job_id
            )));
        }
        jobs::cancel_once(
            &tx,
            &row.summary.repo,
            row.summary.pr,
            row.summary.seq,
            "operator",
            now,
        )?;
        mailbox::kick(&tx, &row.summary.repo)?;
        audit(&tx, now, why, "cancel-job", &row.summary.job_id)?;
        tx.commit()?;
        self.wake();
        Ok(())
    }

    /// Deletes a finished job row. Refuses if missing, still active
    /// (`ended_at IS NULL` or `answer_json IS NULL`), live `.running` flock is
    /// held, its PR record is open, uncleaned, or unreadable, or legacy flow
    /// files wait to be imported.
    pub fn delete_job(&mut self, job_id: &str, why: &Why) -> Result<()> {
        let now = crate::flow::jobs::now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        current_flow(&self.data)?;
        let Some(row) = jobs::load_by_id(&tx, job_id)? else {
            return Err(FlowDbError::Refused(format!(
                "no job {job_id} in flow.db (expected OWNER/REPO#PR-SEQ)"
            )));
        };
        if row.summary.ended_at.is_none() || row.answer_json.is_none() {
            return Err(FlowDbError::Refused(format!(
                "job {} is still active: cancel or wait for it first",
                row.summary.job_id
            )));
        }
        let path = self
            .data
            .join("flow")
            .join(&row.summary.repo)
            .join(format!("{}-{}.job", row.summary.pr, row.summary.seq));
        if crate::flow::jobs::running_flock_held(&path) {
            return Err(FlowDbError::Refused(format!(
                "job {} still has a live worker holding .running",
                row.summary.job_id
            )));
        }
        if let Some(raw) = records::load_rows(&tx, &row.summary.repo, Some(row.summary.pr))?
            .into_iter()
            .next()
        {
            let mut record =
                records::parse_record(&row.summary.repo, row.summary.pr, &raw.record_json)?;
            if let Some(reason) = record.uncleaned_reason() {
                return Err(FlowDbError::Refused(format!(
                    "job {} belongs to PR {}#{} which cannot be deleted yet ({reason})",
                    row.summary.job_id, row.summary.repo, row.summary.pr
                )));
            }
            if raw.summary.open {
                return Err(FlowDbError::Refused(format!(
                    "job {} belongs to open PR {}#{}: wait for the PR to close and finish cleanup first",
                    row.summary.job_id, row.summary.repo, row.summary.pr
                )));
            }
            let mut removed_ids = Vec::new();
            record.jobs.retain(|work| {
                if jobs::work_matches_job(work, &row.summary.repo, row.summary.pr, row.summary.seq)
                {
                    removed_ids.push(work.job.id.clone());
                    false
                } else {
                    true
                }
            });
            let mut stopping_changed = false;
            for id in &removed_ids {
                stopping_changed |= record.memory.stopping.remove(id);
            }
            if !removed_ids.is_empty() || stopping_changed {
                records::save(&tx, &row.summary.repo, row.summary.pr, &record, now)?;
            }
        }
        jobs::delete(&tx, &row.summary.repo, row.summary.pr, row.summary.seq)?;
        audit(&tx, now, why, "delete-job", &row.summary.job_id)?;
        tx.commit()?;
        crate::flow::jobs::reap_stale_running(&path);
        give_back(&self.conn)?;
        Ok(())
    }

    /// Prunes finished jobs older than `older_than_days` days that have no live
    /// `.running` lock and whose PR record is neither open, uncleaned, nor
    /// unreadable. Never prunes active/unreaped jobs.
    pub fn prune_jobs(&mut self, older_than_days: u64, why: &Why) -> Result<usize> {
        let now = crate::flow::jobs::now();
        let cutoff = now.saturating_sub(older_than_days.saturating_mul(86_400));
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        current_flow(&self.data)?;
        let gone = jobs::prune(&tx, &self.data, cutoff)?;
        audit(
            &tx,
            now,
            why,
            "prune-jobs",
            &format!("{gone} finished jobs older than {older_than_days}d"),
        )?;
        tx.commit()?;
        if gone > 0 {
            give_back(&self.conn)?;
        }
        Ok(gone)
    }
}
