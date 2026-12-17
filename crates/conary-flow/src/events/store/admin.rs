//! `flow.db` by hand (`cn flow db`): what's in it, and repairing it, each
//! change one `IMMEDIATE` transaction with its audit row, under the same
//! wait for other writers as conaryd's own, so it's safe while conaryd
//! runs. A change that may let a pass start sooner touches the worker's
//! nudge ([`super::nudge`]), so a sleeping worker sees it at once. Nothing
//! here changes or removes an audit row: the database refuses to. While an
//! exported `events.json` or `deliveries.json` waits to be imported, a
//! change to what it holds is refused ([`current`]): the import would
//! replace it.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;

use super::legacy::{self, DELIVERIES, EVENTS, Exported, LegacyMailbox};
use super::mailbox::{self, Recovery};
use super::{DB, FlowDbError, Open, Result, WorkerLock, checkpoint, connect, give_back, int, size};
use crate::cache::{REASON, one_line};
use crate::flow::Pause;

/// Who changed the database, and why: kept in its audit row.
#[derive(Debug, Clone)]
pub struct Why {
    actor: String,
    why: String,
}

impl Why {
    /// `actor`'s change, for `why`: refused when either is blank, or `why`
    /// is longer than a thousand bytes or holds a control character.
    pub fn new(actor: &str, why: &str) -> Result<Self> {
        let (actor, why) = (actor.trim(), why.trim());
        if actor.is_empty() {
            return Err(FlowDbError::Refused(
                "a change to flow.db needs its actor".into(),
            ));
        }
        if why.is_empty() {
            return Err(FlowDbError::Refused(
                "a change to flow.db needs a reason: --reason".into(),
            ));
        }
        if !one_line(why) {
            return Err(FlowDbError::Refused(format!(
                "--reason is one line of at most {REASON} bytes"
            )));
        }
        Ok(Self {
            actor: actor.into(),
            why: why.into(),
        })
    }
}

/// Appends an audit row, in the change's own transaction.
/// Refuses a change to what `name` (`events.json` or `deliveries.json`)
/// holds while that file waits in `data` to be imported: the next open
/// that imports replaces it with the file's, so the change would be lost.
/// Asked inside the change's `IMMEDIATE` transaction, so an export (which
/// writes the files inside its own) is either seen or comes after.
pub(crate) fn current(data: &Path, name: &str) -> Result<()> {
    legacy::refuse_if_exporting(data)?;
    match legacy::waiting(data)?
        .into_iter()
        .find(|f| f.starts_with(name))
    {
        Some(file) => Err(FlowDbError::Refused(format!(
            "{} waits to be imported, and replaces what flow.db holds of it when conaryd next \
             starts: start conaryd to import it first, or change it for the conaryd it was \
             exported for",
            data.join(file).display()
        ))),
        None => Ok(()),
    }
}

/// Refuses a change to `pr_records` or `jobs` while any exported legacy flow
/// record or job sidecar waits in `data/flow/` to be imported.
pub(super) fn current_flow(data: &Path) -> Result<()> {
    legacy::refuse_if_exporting(data)?;
    match legacy::waiting(data)?
        .into_iter()
        .find(|f| f.starts_with("flow/"))
    {
        Some(file) => Err(FlowDbError::Refused(format!(
            "{} waits to be imported, and replaces what flow.db holds of it when conaryd next \
             starts: start conaryd to import it first, or change it for the conaryd it was \
             exported for",
            data.join(file).display()
        ))),
        None => Ok(()),
    }
}

pub(crate) fn audit(
    conn: &Connection,
    at: u64,
    why: &Why,
    action: &str,
    detail: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO audit (at, actor, action, detail, why) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![int(at, "time")?, why.actor, action, detail, why.why],
    )?;
    Ok(())
}

/// How many rows of each the database holds.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Counts {
    pub deliveries: u64,
    /// Of `deliveries`, those expired, until the next prune drops them.
    pub deliveries_expired: u64,
    pub mailbox_repos: u64,
    pub pending: u64,
    pub running: u64,
    pub recovery: u64,
    pub waits: u64,
    pub status_events: u64,
    pub owned_statuses: u64,
    pub failures: u64,
    pub pr_records: u64,
    pub pr_records_open: u64,
    pub pr_records_closed: u64,
    pub jobs: u64,
    pub jobs_running: u64,
    pub jobs_finished: u64,
    pub audit: u64,
}

/// Where the database is, its schema, what it holds, and its files' sizes.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub path: PathBuf,
    pub user_version: i64,
    pub counts: Counts,
    pub limited: Option<u64>,
    pub machine_pause: Option<Pause>,
    /// When `events.json` or `deliveries.json` were last imported.
    pub legacy_imported_at: Option<u64>,
    /// Legacy files beside it that conaryd imports as it next starts.
    pub legacy_waiting: Vec<String>,
    pub db_bytes: u64,
    pub wal_bytes: u64,
}

/// An audit row.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AuditEntry {
    pub id: i64,
    pub at: i64,
    pub actor: String,
    pub action: String,
    pub detail: String,
    pub why: String,
}

/// What `PRAGMA wal_checkpoint(TRUNCATE)` came to.
#[derive(Debug, Clone, Serialize)]
pub struct Checkpoint {
    /// Whether a reader or writer kept it from finishing: run it again.
    pub busy: bool,
    pub log_frames: i64,
    pub checkpointed_frames: i64,
    pub wal_bytes: u64,
}

/// The flow's database open by hand: one that's there, at this build's
/// schema. It's never made, nor what came before it imported: conaryd
/// does that as it starts.
pub struct FlowDb {
    pub(super) data: PathBuf,
    pub(super) conn: Connection,
}

impl FlowDb {
    /// The database in the data directory `data`.
    pub fn open(data: &Path) -> Result<Self> {
        Ok(Self {
            data: data.to_path_buf(),
            conn: connect(data, Open::Existing)?,
        })
    }

    /// The database's file.
    pub fn path(&self) -> PathBuf {
        self.data.join(DB)
    }

    pub fn status(&mut self) -> Result<Status> {
        let now = int(crate::flow::jobs::now(), "time")?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        let count = |sql: &str| -> Result<u64> {
            let n: i64 = tx.query_row(sql, [], |r| r.get(0))?;
            super::uint(n, "count")
        };
        let expired: i64 = tx.query_row(
            "SELECT count(*) FROM deliveries WHERE expires_at <= ?1",
            [now],
            |r| r.get(0),
        )?;
        let counts = Counts {
            deliveries: count("SELECT count(*) FROM deliveries")?,
            deliveries_expired: super::uint(expired, "count")?,
            mailbox_repos: count("SELECT count(*) FROM mailbox_repos")?,
            pending: count("SELECT count(*) FROM mailbox_repos WHERE pending")?,
            running: count("SELECT count(*) FROM mailbox_repos WHERE running")?,
            recovery: count("SELECT count(*) FROM mailbox_repos WHERE recovery_at IS NOT NULL")?,
            waits: count("SELECT count(*) FROM waits")?,
            status_events: count("SELECT count(*) FROM status_events")?,
            owned_statuses: count("SELECT count(*) FROM owned_statuses")?,
            failures: count("SELECT count(*) FROM failures")?,
            pr_records: count("SELECT count(*) FROM pr_records")?,
            pr_records_open: count("SELECT count(*) FROM pr_records WHERE open = 1")?,
            pr_records_closed: count("SELECT count(*) FROM pr_records WHERE open = 0")?,
            jobs: count("SELECT count(*) FROM jobs")?,
            jobs_running: count("SELECT count(*) FROM jobs WHERE ended_at IS NULL")?,
            jobs_finished: count("SELECT count(*) FROM jobs WHERE ended_at IS NOT NULL")?,
            audit: count("SELECT count(*) FROM audit")?,
        };
        let state = mailbox::load(&tx)?;
        let imported: Option<String> = tx
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'legacy_imported_at'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let user_version = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        tx.commit()?;
        Ok(Status {
            path: self.path(),
            user_version,
            counts,
            limited: state.limited,
            machine_pause: state.machine_pause,
            legacy_imported_at: imported.and_then(|at| at.parse().ok()),
            legacy_waiting: legacy::waiting(&self.data)?,
            db_bytes: size(&self.data, ""),
            wal_bytes: size(&self.data, "-wal"),
        })
    }

    /// The mailbox, every field decoded, in the shape `events.json` kept
    /// it; only `repo`'s, any spelling of it, when one is given.
    pub fn mailbox(&mut self, repo: Option<&str>) -> Result<LegacyMailbox> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        let mut all = LegacyMailbox::of(mailbox::load(&tx)?, mailbox::owned_all(&tx)?);
        tx.commit()?;
        if let Some(repo) = repo {
            let repo = repo.to_lowercase();
            let mine = |r: &String| *r == repo;
            all.pending.retain(mine);
            all.running.retain(mine);
            all.status_events.retain(|r, _| mine(r));
            all.owned_statuses.retain(|r, _| mine(r));
            all.failures.retain(|r, _| mine(r));
            all.waits.retain(|r, _| mine(r));
            all.recovery.retain(|r, _| mine(r));
        }
        Ok(all)
    }

    /// Drops `repo`'s recovery: its retry runs at once, as a kick does,
    /// its count of failed passes starting again. Refused when none is
    /// booked.
    pub fn clear_recovery(&mut self, repo: &str, why: &Why) -> Result<Recovery> {
        let repo = repo.to_lowercase();
        let data = &self.data;
        let cleared = mailbox::change(&mut self.conn, |s, conn| {
            current(data, EVENTS)?;
            let Some(recovery) = s.recovery.remove(&repo) else {
                return Err(FlowDbError::Refused(format!(
                    "{repo} has no recovery booked"
                )));
            };
            s.pending.insert(repo.clone());
            audit(
                conn,
                crate::flow::jobs::now(),
                why,
                "clear-recovery",
                &format!(
                    "{repo}: its retry at {} after {} failed passes runs now",
                    recovery.at, recovery.attempts
                ),
            )?;
            Ok(recovery)
        })?;
        self.wake();
        Ok(cleared)
    }

    /// Drops the hold GitHub's rate limit put on every repository: what it
    /// held them until. Refused when there's none.
    pub fn clear_limit(&mut self, why: &Why) -> Result<u64> {
        let data = &self.data;
        let until = mailbox::change(&mut self.conn, |s, conn| {
            current(data, EVENTS)?;
            let Some(until) = s.limited.take() else {
                return Err(FlowDbError::Refused(
                    "GitHub's rate limit holds no repository".into(),
                ));
            };
            audit(
                conn,
                crate::flow::jobs::now(),
                why,
                "clear-limit",
                &format!("the hold until {until}"),
            )?;
            Ok(until)
        })?;
        self.wake();
        Ok(until)
    }

    /// Takes `repo` off running, its pass to run again: what a worker does
    /// for every repository as it starts. Refused while a worker runs the
    /// mailbox, whose pass of it may well be running.
    pub fn unstick_running(&mut self, repo: &str, why: &Why) -> Result<()> {
        let _lock = WorkerLock::take(&self.data)?;
        let repo = repo.to_lowercase();
        let data = &self.data;
        mailbox::change(&mut self.conn, |s, conn| {
            current(data, EVENTS)?;
            if !s.running.remove(&repo) {
                return Err(FlowDbError::Refused(format!("{repo} isn't running")));
            }
            s.pending.insert(repo.clone());
            audit(
                conn,
                crate::flow::jobs::now(),
                why,
                "unstick-running",
                &format!("{repo}: off running, pending"),
            )
        })
    }

    /// Drops the deliveries expired now: how many went.
    pub fn prune_deliveries(&mut self, why: &Why) -> Result<usize> {
        let now = crate::flow::jobs::now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        current(&self.data, DELIVERIES)?;
        let gone = tx.execute(
            "DELETE FROM deliveries WHERE expires_at <= ?1",
            [int(now, "time")?],
        )?;
        audit(
            &tx,
            now,
            why,
            "prune-deliveries",
            &format!("{gone} expired"),
        )?;
        tx.commit()?;
        give_back(&self.conn)?;
        Ok(gone)
    }

    /// Drops every delivery, expired or not: a redelivery of one is taken
    /// again. How many went.
    pub fn clear_deliveries(&mut self, why: &Why) -> Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        current(&self.data, DELIVERIES)?;
        let gone = tx.execute("DELETE FROM deliveries", [])?;
        audit(
            &tx,
            crate::flow::jobs::now(),
            why,
            "clear-deliveries",
            &format!("{gone} deliveries"),
        )?;
        tx.commit()?;
        give_back(&self.conn)?;
        Ok(gone)
    }

    /// Moves the write-ahead log into the database and truncates it, then
    /// gives free pages back: its audit row first, so it's in what's
    /// moved.
    pub fn checkpoint(&mut self, why: &Why) -> Result<Checkpoint> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        audit(
            &tx,
            crate::flow::jobs::now(),
            why,
            "checkpoint",
            "wal_checkpoint(TRUNCATE), incremental_vacuum",
        )?;
        tx.commit()?;
        give_back(&self.conn)?;
        let (busy, log_frames, checkpointed_frames) = checkpoint(&self.conn)?;
        Ok(Checkpoint {
            busy,
            log_frames,
            checkpointed_frames,
            wal_bytes: size(&self.data, "-wal"),
        })
    }

    /// The audit, newest first.
    pub fn audit(&self, limit: u32) -> Result<Vec<AuditEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, at, actor, action, detail, why FROM audit ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit], |r| {
            Ok(AuditEntry {
                id: r.get(0)?,
                at: r.get(1)?,
                actor: r.get(2)?,
                action: r.get(3)?,
                detail: r.get(4)?,
                why: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Writes `events.json` and `deliveries.json` back for a conaryd from
    /// before `flow.db` ([`legacy`]).
    pub fn export_legacy(&mut self, force: bool, why: &Why) -> Result<Exported> {
        legacy::export(&self.data, &mut self.conn, force, why)
    }

    /// Wakes a sleeping worker to look at the mailbox again. The change is
    /// made either way: one that can't be woken sees it at its next wake.
    pub(super) fn wake(&self) {
        if let Err(e) = super::nudge(&self.data) {
            eprintln!("the change is made; a sleeping conaryd sees it at its next wake ({e})");
        }
    }
}
