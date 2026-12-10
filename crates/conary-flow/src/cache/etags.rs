//! GitHub's answers to a reader's reads, kept with the ETag each came with.
//! A read sends the ETag back, and GitHub answers 304, at no cost to the
//! primary rate limit, when nothing changed: so a sync or a pass that finds
//! nothing new costs almost none of the quota every automation on the box
//! shares. A kept body is used only on that 304. An entry whose ETag can't
//! go back is a miss, and asked for again.

use std::io;
use std::str::FromStr;

use rusqlite::{OptionalExtension, TransactionBehavior};

use super::{Cache, evict, now_ms};

/// Whose answers: the ledger writer's (`cn`'s sync, ingest and class) or
/// the flow's (conaryd's passes and `cn flow`). GitHub's ETags vary with
/// the token, and the two read with their own, so each keeps its own even
/// in one database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    Ledger,
    Flow,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ledger => "ledger",
            Self::Flow => "flow",
        }
    }
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Scope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ledger" => Ok(Self::Ledger),
            "flow" => Ok(Self::Flow),
            _ => Err(format!("{s:?} isn't a scope: ledger or flow")),
        }
    }
}

/// One scope's answers in a [`Cache`]. Clones are the same.
#[derive(Clone)]
pub struct Etags {
    cache: Cache,
    scope: Scope,
}

/// Minimum age before a cache hit refreshes `last_used_at` (1 hour), keeping
/// hot reads read-only and free of WAL write contention.
pub(crate) const TOUCH_INTERVAL_MS: i64 = 3_600_000;

impl Etags {
    pub(super) fn new(cache: Cache, scope: Scope) -> Self {
        Self { cache, scope }
    }

    /// The cache they're in.
    pub fn cache(&self) -> &Cache {
        &self.cache
    }

    pub fn scope(&self) -> Scope {
        self.scope
    }

    /// The ETag and body kept for `url`, if any. Reading it refreshes
    /// `last_used_at` once it is at least an hour old, so it stays as long as
    /// it's read without turning every cache hit into a SQLite write. An entry
    /// past the TTL, or whose ETag couldn't be sent back, is none; so is one
    /// the database can't give.
    pub fn get(&self, url: &str) -> Option<(String, Vec<u8>)> {
        self.get_at(url, now_ms())
    }

    pub(crate) fn get_at(&self, url: &str, now: i64) -> Option<(String, Vec<u8>)> {
        let since = now.saturating_sub(self.cache.limits().ttl_ms());
        let scope = self.scope.as_str();
        self.cache
            .run(|conn| {
                let row = conn
                    .prepare_cached(
                        "SELECT etag, body, last_used_at FROM etags
                         WHERE scope = ?1 AND url = ?2 AND last_used_at >= ?3",
                    )?
                    .query_row(rusqlite::params![scope, url, since], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Vec<u8>>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    })
                    .optional()?;
                let Some((etag, body, last_used_at)) = row else {
                    return Ok(None);
                };
                if !sendable(&etag) {
                    return Ok(None);
                }
                if now.saturating_sub(last_used_at) >= TOUCH_INTERVAL_MS {
                    match conn
                        .prepare_cached(
                            "UPDATE etags SET last_used_at = ?3
                             WHERE scope = ?1 AND url = ?2 AND last_used_at < ?3",
                        )?
                        .execute(rusqlite::params![scope, url, now])
                    {
                        Ok(_) => {}
                        Err(e) if super::healable(&e) => return Err(e),
                        Err(_) => {}
                    }
                }
                Ok(Some((etag, body)))
            })
            .ok()
            .flatten()
    }

    /// Keeps `body`, as `url` answered with `etag`, in place of what was;
    /// over the cap, the least recently used go. An ETag that couldn't go
    /// back isn't kept.
    pub fn put(&self, url: &str, etag: &str, body: &[u8]) -> io::Result<()> {
        self.put_at(url, etag, body, now_ms())
    }

    pub(crate) fn put_at(&self, url: &str, etag: &str, body: &[u8], now: i64) -> io::Result<()> {
        if !sendable(etag) {
            return Ok(());
        }
        let size = i64::try_from(url.len() + etag.len() + body.len()).unwrap_or(i64::MAX);
        let (scope, limits) = (self.scope.as_str(), self.cache.limits());
        self.cache
            .run(|conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.prepare_cached(
                    "INSERT INTO etags (scope, url, etag, updated_at, last_used_at, size_bytes, body)
                     VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)
                     ON CONFLICT (scope, url) DO UPDATE SET
                        etag = excluded.etag, updated_at = excluded.updated_at,
                        last_used_at = excluded.last_used_at,
                        size_bytes = excluded.size_bytes, body = excluded.body",
                )?
                .execute(rusqlite::params![scope, url, etag, now, size, body])?;
                evict(&tx, limits)?;
                tx.commit()
            })
            .map_err(io::Error::other)
    }
}

/// Whether `etag` can go back as `If-None-Match`: one line of visible
/// characters, as GitHub gives them.
pub(crate) fn sendable(etag: &str) -> bool {
    !etag.is_empty() && etag.bytes().all(|b| (0x20..0x7f).contains(&b))
}
