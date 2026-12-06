//! The webhook deliveries already taken, each kept a day after it came so
//! a redelivery within the day is taken once. A delivery is recorded in
//! the transaction that queues its kicks, so it's recorded if and only if
//! they are. An expired one stays until the next prune, which drops them
//! all by an indexed delete: at the listener's first delivery and every
//! [`PRUNE_EVERY`] after, by the clock it takes them at, and by hand (`cn
//! flow db deliveries prune`). Until then it's no longer taken as seen.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::{Result, give_back, int};

/// How long a delivery is kept, in seconds.
pub const LIFETIME: u64 = 86400;

/// How many deliveries are recorded between prunes.
pub const PRUNE_EVERY: u32 = 500;

/// Whether delivery `id` was taken and hasn't expired at `now`.
pub(crate) fn seen(conn: &Connection, id: &str, now: u64) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM deliveries WHERE delivery_id = ?1 AND expires_at > ?2",
            params![id, int(now, "time")?],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Records delivery `id`, taken at `now`, with what `queue` does to the
/// mailbox, in one `IMMEDIATE` transaction; `false`, and nothing done,
/// when another took it first.
pub(crate) fn deliver(
    conn: &mut Connection,
    id: &str,
    now: u64,
    queue: impl FnOnce(&Connection) -> Result<()>,
) -> Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if seen(&tx, id, now)? {
        return Ok(false);
    }
    queue(&tx)?;
    record(&tx, id, now)?;
    tx.commit()?;
    Ok(true)
}

/// Records delivery `id` as taken at `now`, over an expired record of it.
pub(crate) fn record(conn: &Connection, id: &str, now: u64) -> Result<()> {
    conn.execute(
        "INSERT INTO deliveries (delivery_id, received_at, expires_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (delivery_id) DO UPDATE SET
             received_at = excluded.received_at, expires_at = excluded.expires_at",
        params![
            id,
            int(now, "time")?,
            int(now.saturating_add(LIFETIME), "time")?
        ],
    )?;
    Ok(())
}

/// Drops every delivery expired at `now`, and gives the pages they held
/// back: how many went.
pub(crate) fn prune(conn: &Connection, now: u64) -> Result<usize> {
    let gone = conn.execute(
        "DELETE FROM deliveries WHERE expires_at <= ?1",
        [int(now, "time")?],
    )?;
    if gone > 0 {
        give_back(conn)?;
    }
    Ok(gone)
}
