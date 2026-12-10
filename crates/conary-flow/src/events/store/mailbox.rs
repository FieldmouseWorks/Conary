//! The mailbox as `flow.db` keeps it. A change the queue decides from the
//! mailbox whole ([`change`]) reads it in an `IMMEDIATE` transaction,
//! changes it, and writes back only the rows that changed, so a change `cn
//! flow db` made from another process is never written over. A change of
//! one repository's rows that needs nothing else of it (a kick, a status
//! event, a failed pass) is one statement on those rows ([`kick`],
//! [`status`], [`fail`]), and a read of one value reads its row
//! ([`limited`], [`recovery`]). Owned statuses, which can be many, are
//! asked of one at a time ([`owned`], [`own`]).

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::{FlowDbError, Result, int, uint};
use crate::flow::Pause;

/// How long a status the flow posted is its own: a status event for it
/// within the day is its own echo.
pub(crate) const OWNED_LIFETIME: u64 = 86400;

/// The mailbox: the repositories whose passes run, one pass at a time
/// each, and each one's dirty bit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct State {
    pub(crate) pending: BTreeSet<String>,
    /// The repositories whose passes are running, one pass each.
    pub(crate) running: BTreeSet<String>,
    pub(crate) status_events: BTreeMap<String, BTreeSet<u64>>,
    pub(crate) failures: BTreeMap<String, BTreeMap<u64, u32>>,
    /// One home for a PR's next unconsumed booking, replaced by each pass.
    /// A repository whose pass has finished keeps its entry, perhaps
    /// empty: the mailbox knows of it.
    pub(crate) waits: BTreeMap<String, BTreeMap<u64, u64>>,
    /// A repo whose whole pass failed, until a pass of it finishes.
    pub(crate) recovery: BTreeMap<String, Recovery>,
    /// Until when GitHub's rate limit, met by a pass, holds every
    /// repository: all of them ask GitHub with one token command's tokens,
    /// and every pass also asks the anchor's repository.
    pub(crate) limited: Option<u64>,
    /// Last machine pause acted on by a take, so a newly written machine
    /// pause promotes every vacating (or running) repo once to drain it.
    pub(crate) machine_pause: Option<Pause>,
}

/// A repository's booked retry after its whole pass failed: when it runs
/// again, and how many of its passes in a row have failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recovery {
    pub at: u64,
    pub attempts: u32,
}

/// A repository's row of `mailbox_repos`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RepoRow {
    pending: bool,
    running: bool,
    recovery: Option<Recovery>,
    has_waits: bool,
    has_failures: bool,
}

impl State {
    /// Each repository's `mailbox_repos` row: every one pending, running,
    /// recovering, or keeping bookings or failure counts.
    fn rows(&self) -> BTreeMap<&str, RepoRow> {
        let mut rows: BTreeMap<&str, RepoRow> = BTreeMap::new();
        for repo in &self.pending {
            rows.entry(repo).or_default().pending = true;
        }
        for repo in &self.running {
            rows.entry(repo).or_default().running = true;
        }
        for (repo, recovery) in &self.recovery {
            rows.entry(repo).or_default().recovery = Some(*recovery);
        }
        for repo in self.waits.keys() {
            rows.entry(repo).or_default().has_waits = true;
        }
        for repo in self.failures.keys() {
            rows.entry(repo).or_default().has_failures = true;
        }
        rows
    }
}

/// Reads the mailbox whole, in a transaction of its own so it's one
/// moment's.
pub(crate) fn read(conn: &mut Connection) -> Result<State> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let state = load(&tx)?;
    tx.commit()?;
    Ok(state)
}

/// Changes the mailbox by `f`, in one `IMMEDIATE` transaction: read whole,
/// changed, and the rows that changed written. `f` is given the
/// transaction too, for what isn't in [`State`]. When `f` refuses, nothing
/// is written.
pub(crate) fn change<T, E>(
    conn: &mut Connection,
    f: impl FnOnce(&mut State, &Connection) -> std::result::Result<T, E>,
) -> std::result::Result<T, E>
where
    E: From<FlowDbError>,
{
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(FlowDbError::from)?;
    let old = load(&tx)?;
    let mut new = old.clone();
    let result = f(&mut new, &tx)?;
    save(&tx, &old, &new)?;
    tx.commit().map_err(FlowDbError::from)?;
    Ok(result)
}

/// The mailbox as the database holds it, owned statuses apart.
pub(crate) fn load(conn: &Connection) -> Result<State> {
    let mut state = State::default();
    let mut repos = conn.prepare_cached(
        "SELECT repo, pending, running, recovery_at, recovery_attempts, has_waits, has_failures
         FROM mailbox_repos",
    )?;
    let mut rows = repos.query([])?;
    while let Some(row) = rows.next()? {
        let repo: String = row.get(0)?;
        if row.get::<_, bool>(1)? {
            state.pending.insert(repo.clone());
        }
        if row.get::<_, bool>(2)? {
            state.running.insert(repo.clone());
        }
        if let Some(at) = row.get::<_, Option<i64>>(3)? {
            let attempts = attempts_of(&repo, row.get(4)?)?;
            state.recovery.insert(
                repo.clone(),
                Recovery {
                    at: uint(at, "recovery time")?,
                    attempts,
                },
            );
        }
        if row.get::<_, bool>(5)? {
            state.waits.entry(repo.clone()).or_default();
        }
        if row.get::<_, bool>(6)? {
            state.failures.entry(repo).or_default();
        }
    }
    let mut waits = conn.prepare_cached("SELECT repo, pr, wake_at FROM waits")?;
    let mut rows = waits.query([])?;
    while let Some(row) = rows.next()? {
        state
            .waits
            .entry(row.get(0)?)
            .or_default()
            .insert(uint(row.get(1)?, "PR")?, uint(row.get(2)?, "booking")?);
    }
    let mut events = conn.prepare_cached("SELECT repo, status_id FROM status_events")?;
    let mut rows = events.query([])?;
    while let Some(row) = rows.next()? {
        state
            .status_events
            .entry(row.get(0)?)
            .or_default()
            .insert(uint(row.get(1)?, "status ID")?);
    }
    let mut failures = conn.prepare_cached("SELECT repo, pr, count FROM failures")?;
    let mut rows = failures.query([])?;
    while let Some(row) = rows.next()? {
        let count = u32::try_from(row.get::<_, i64>(2)?)
            .map_err(|_| FlowDbError::Refused("flow.db holds a failure count past u32".into()))?;
        state
            .failures
            .entry(row.get(0)?)
            .or_default()
            .insert(uint(row.get(1)?, "PR")?, count);
    }
    state.limited = global(conn, "limited")?;
    state.machine_pause = global(conn, "machine_pause")?;
    Ok(state)
}

/// A value of `mailbox_global`.
fn global<T: serde::de::DeserializeOwned>(conn: &Connection, key: &str) -> Result<Option<T>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT value_json FROM mailbox_global WHERE key = ?1",
            [key],
            |r| r.get(0),
        )
        .optional()?;
    json.map(|json| {
        serde_json::from_str(&json)
            .map_err(|e| FlowDbError::Refused(format!("flow.db's {key} doesn't read: {e}")))
    })
    .transpose()
}

/// Sets or removes a value of `mailbox_global`.
fn set_global<T: Serialize>(conn: &Connection, key: &str, value: Option<&T>) -> Result<()> {
    match value {
        Some(value) => {
            let json = serde_json::to_string(value)
                .map_err(|e| FlowDbError::Refused(format!("{key} doesn't serialize: {e}")))?;
            conn.execute(
                "INSERT INTO mailbox_global (key, value_json) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
                params![key, json],
            )?;
        }
        None => {
            conn.execute("DELETE FROM mailbox_global WHERE key = ?1", [key])?;
        }
    }
    Ok(())
}

/// Writes the rows where `new` differs from `old`, which the database held.
pub(crate) fn save(conn: &Connection, old: &State, new: &State) -> Result<()> {
    let (before, after) = (old.rows(), new.rows());
    for repo in before.keys().filter(|r| !after.contains_key(*r)) {
        conn.execute("DELETE FROM mailbox_repos WHERE repo = ?1", [repo])?;
    }
    for (repo, row) in &after {
        if before.get(repo) == Some(row) {
            continue;
        }
        let at = row
            .recovery
            .map(|r| int(r.at, "recovery time"))
            .transpose()?;
        conn.execute(
            "INSERT INTO mailbox_repos
                 (repo, pending, running, recovery_at, recovery_attempts, has_waits, has_failures)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (repo) DO UPDATE SET
                 pending = excluded.pending, running = excluded.running,
                 recovery_at = excluded.recovery_at,
                 recovery_attempts = excluded.recovery_attempts,
                 has_waits = excluded.has_waits, has_failures = excluded.has_failures",
            params![
                repo,
                row.pending,
                row.running,
                at,
                row.recovery.map_or(0, |r| r.attempts),
                row.has_waits,
                row.has_failures
            ],
        )?;
    }
    let pairs = |m: &BTreeMap<String, BTreeMap<u64, u64>>| -> BTreeMap<(String, u64), u64> {
        m.iter()
            .flat_map(|(repo, w)| w.iter().map(move |(pr, at)| ((repo.clone(), *pr), *at)))
            .collect()
    };
    let (before, after) = (pairs(&old.waits), pairs(&new.waits));
    for (repo, pr) in before.keys().filter(|k| !after.contains_key(*k)) {
        conn.execute(
            "DELETE FROM waits WHERE repo = ?1 AND pr = ?2",
            params![repo, int(*pr, "PR")?],
        )?;
    }
    for ((repo, pr), at) in after.iter().filter(|(k, v)| before.get(*k) != Some(*v)) {
        conn.execute(
            "INSERT INTO waits (repo, pr, wake_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (repo, pr) DO UPDATE SET wake_at = excluded.wake_at",
            params![repo, int(*pr, "PR")?, int(*at, "booking")?],
        )?;
    }
    let ids = |m: &BTreeMap<String, BTreeSet<u64>>| -> BTreeSet<(String, u64)> {
        m.iter()
            .flat_map(|(repo, ids)| ids.iter().map(move |id| (repo.clone(), *id)))
            .collect()
    };
    let (before, after) = (ids(&old.status_events), ids(&new.status_events));
    for (repo, id) in before.difference(&after) {
        conn.execute(
            "DELETE FROM status_events WHERE repo = ?1 AND status_id = ?2",
            params![repo, int(*id, "status ID")?],
        )?;
    }
    for (repo, id) in after.difference(&before) {
        status(conn, repo, *id)?;
    }
    let counts = |m: &BTreeMap<String, BTreeMap<u64, u32>>| -> BTreeMap<(String, u64), u32> {
        m.iter()
            .flat_map(|(repo, f)| f.iter().map(move |(pr, n)| ((repo.clone(), *pr), *n)))
            .collect()
    };
    let (before, after) = (counts(&old.failures), counts(&new.failures));
    for (repo, pr) in before.keys().filter(|k| !after.contains_key(*k)) {
        conn.execute(
            "DELETE FROM failures WHERE repo = ?1 AND pr = ?2",
            params![repo, int(*pr, "PR")?],
        )?;
    }
    for ((repo, pr), count) in after.iter().filter(|(k, v)| before.get(*k) != Some(*v)) {
        conn.execute(
            "INSERT INTO failures (repo, pr, count) VALUES (?1, ?2, ?3)
             ON CONFLICT (repo, pr) DO UPDATE SET count = excluded.count",
            params![repo, int(*pr, "PR")?, count],
        )?;
    }
    if old.limited != new.limited {
        set_global(conn, "limited", new.limited.as_ref())?;
    }
    if old.machine_pause != new.machine_pause {
        set_global(conn, "machine_pause", new.machine_pause.as_ref())?;
    }
    Ok(())
}

/// Until when GitHub's rate limit, met by a pass, holds every repository,
/// as the database holds it: one row read, not the mailbox whole.
pub(crate) fn limited(conn: &Connection) -> Result<Option<u64>> {
    global(conn, "limited")
}

/// `repo`'s booked recovery, if its last pass failed: one row read.
pub(crate) fn recovery(conn: &Connection, repo: &str) -> Result<Option<Recovery>> {
    let row: Option<(Option<i64>, i64)> = conn
        .query_row(
            "SELECT recovery_at, recovery_attempts FROM mailbox_repos WHERE repo = ?1",
            [repo],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((Some(at), attempts)) = row else {
        return Ok(None);
    };
    Ok(Some(Recovery {
        at: uint(at, "recovery time")?,
        attempts: attempts_of(repo, attempts)?,
    }))
}

/// A recovery's attempts as the database keeps them: refused past `u32`.
fn attempts_of(repo: &str, attempts: i64) -> Result<u32> {
    u32::try_from(attempts).map_err(|_| {
        FlowDbError::Refused(format!("flow.db holds {repo}'s recovery attempts past u32"))
    })
}

/// Ends `repo`'s running pass as failed at `now`, in one `IMMEDIATE`
/// transaction: its recovery booked by one `UPDATE ... RETURNING`, after
/// `backoff_secs(attempts)` from `now` and no sooner than `until`, GitHub's
/// rate limit, which then holds every repository until it too, a later hold
/// already booked kept. `None`, and nothing written, when no pass of it was
/// running.
pub(crate) fn fail(
    conn: &mut Connection,
    repo: &str,
    now: u64,
    until: Option<u64>,
) -> Result<Option<Recovery>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Every SET reads the row as it was: a repo with no recovery booked
    // has had no failed pass in a row, whatever its attempts column says.
    let booked: Option<(i64, i64)> = tx
        .query_row(
            "UPDATE mailbox_repos SET
                 running = 0,
                 recovery_at = max(
                     ?2 + ?4 * (1 << min(
                         CASE WHEN recovery_at IS NULL THEN 0 ELSE recovery_attempts END, ?5)),
                     ?3),
                 recovery_attempts = min(
                     CASE WHEN recovery_at IS NULL THEN 0 ELSE recovery_attempts END + 1, ?6)
             WHERE repo = ?1 AND running = 1
             RETURNING recovery_at, recovery_attempts",
            params![
                repo,
                int(now, "time")?,
                int(until.unwrap_or(0), "time")?,
                int(BACKOFF.0, "backoff")?,
                BACKOFF.1,
                i64::from(u32::MAX)
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((at, attempts)) = booked else {
        return Ok(None);
    };
    if let Some(until) = until {
        let held: Option<u64> = global(&tx, "limited")?;
        set_global(&tx, "limited", Some(&held.map_or(until, |h| h.max(until))))?;
    }
    let recovery = Recovery {
        at: uint(at, "recovery time")?,
        attempts: attempts_of(repo, attempts)?,
    };
    tx.commit()?;
    Ok(Some(recovery))
}

/// A failed pass's retry: [`BACKOFF`]`.0` seconds, doubling with each
/// failure in a row up to `2^`[`BACKOFF`]`.1` times that.
pub(crate) fn backoff_secs(attempts: u32) -> u64 {
    BACKOFF.0 * (1u64 << attempts.min(BACKOFF.1))
}

/// The first retry's wait in seconds, and the most times it doubles: 60
/// seconds, up to 64 minutes.
const BACKOFF: (u64, u32) = (60, 6);

/// Sets `repo`'s dirty bit: a pass of it runs.
pub(crate) fn kick(conn: &Connection, repo: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO mailbox_repos (repo, pending) VALUES (?1, 1)
         ON CONFLICT (repo) DO UPDATE SET pending = 1",
        [repo.to_lowercase()],
    )?;
    Ok(())
}

/// Keeps a status event of `repo`'s until a pass of it sees whether the
/// flow posted it.
pub(crate) fn status(conn: &Connection, repo: &str, id: u64) -> Result<()> {
    conn.execute(
        "INSERT INTO status_events (repo, status_id) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
        params![repo.to_lowercase(), int(id, "status ID")?],
    )?;
    Ok(())
}

/// Whether the flow posted `repo`'s status `id`, by its own record, which
/// keeps a status until the next one of the repository's is recorded a
/// day after.
pub(crate) fn owned(conn: &Connection, repo: &str, id: u64) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM owned_statuses WHERE repo = ?1 AND status_id = ?2",
            params![repo, int(id, "status ID")?],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Records that the flow posted `repo`'s status `id` at `now`, after
/// dropping the repository's own statuses a day old.
pub(crate) fn own(conn: &Connection, repo: &str, id: u64, now: u64) -> Result<()> {
    let repo = repo.to_lowercase();
    conn.execute(
        "DELETE FROM owned_statuses WHERE repo = ?1 AND expires_at <= ?2",
        params![repo, int(now, "time")?],
    )?;
    conn.execute(
        "INSERT INTO owned_statuses (repo, status_id, expires_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (repo, status_id) DO UPDATE SET expires_at = excluded.expires_at",
        params![
            repo,
            int(id, "status ID")?,
            int(now.saturating_add(OWNED_LIFETIME), "time")?
        ],
    )?;
    Ok(())
}

/// Each repository's owned statuses and when each was posted.
pub(crate) fn owned_all(conn: &Connection) -> Result<BTreeMap<String, BTreeMap<u64, u64>>> {
    let mut owned: BTreeMap<String, BTreeMap<u64, u64>> = BTreeMap::new();
    let mut stmt = conn.prepare("SELECT repo, status_id, expires_at FROM owned_statuses")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let expires = uint(row.get(2)?, "owned status's expiry")?;
        owned.entry(row.get(0)?).or_default().insert(
            uint(row.get(1)?, "status ID")?,
            expires.saturating_sub(OWNED_LIFETIME),
        );
    }
    Ok(owned)
}
