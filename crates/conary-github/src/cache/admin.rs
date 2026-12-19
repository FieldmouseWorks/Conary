//! The cache by hand (`cn cache`): what's in it, and changing it, each
//! change one transaction with its audit row, under the same wait for
//! other writers as every other use of it, so it's safe while conaryd and
//! `cn` run. Reading never counts as a use, so looking doesn't keep an
//! entry. Nothing here changes or removes an audit row: the database
//! refuses to.

use conary_core::op::Repo;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;

use super::bases::is_commit;
use super::{Cache, Limits, Scope, now_ms};

/// Why the cache couldn't do what was asked.
#[derive(Debug)]
pub enum CacheError {
    /// The database failed it: nothing was changed.
    Sqlite(rusqlite::Error),
    /// What was asked can't be: nothing was changed.
    Refused(String),
}

impl CacheError {
    /// Whether it was refused before anything was tried.
    pub fn refused(&self) -> bool {
        matches!(self, Self::Refused(_))
    }
}

impl std::fmt::Display for CacheError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "the cache: {e}"),
            Self::Refused(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for CacheError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(e) => Some(e),
            Self::Refused(_) => None,
        }
    }
}

impl From<rusqlite::Error> for CacheError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

/// Who changed the cache by hand, and why: kept in its audit row.
#[derive(Debug, Clone)]
pub struct Audit {
    actor: String,
    reason: String,
}

/// The longest reason kept.
pub(crate) const REASON: usize = 1000;

/// Whether `reason`, trimmed, is one line of at most [`REASON`] bytes:
/// what an audit row keeps, here and in `flow.db`.
pub(crate) fn one_line(reason: &str) -> bool {
    reason.len() <= REASON && !reason.chars().any(char::is_control)
}

impl Audit {
    /// `actor`'s change, for `reason`: refused when either is blank, or
    /// the reason is longer than a thousand bytes or holds a control
    /// character.
    pub fn new(actor: &str, reason: &str) -> Result<Self, CacheError> {
        let (actor, reason) = (actor.trim(), reason.trim());
        if actor.is_empty() {
            return Err(CacheError::Refused(
                "a change to the cache needs its actor".into(),
            ));
        }
        if reason.is_empty() {
            return Err(CacheError::Refused(
                "a change to the cache needs a reason: --reason".into(),
            ));
        }
        if !one_line(reason) {
            return Err(CacheError::Refused(format!(
                "a reason is one line of at most {REASON} bytes"
            )));
        }
        Ok(Self {
            actor: actor.into(),
            reason: reason.into(),
        })
    }
}

/// Which of the cache's tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Table {
    Etags,
    MergeBases,
    AttestMisses,
    /// All of them; never the audit.
    All,
}

/// What the cache holds.
#[derive(Debug, Clone, Serialize)]
pub struct Stats {
    pub path: String,
    pub schema: i64,
    pub ttl_secs: u64,
    pub cap_bytes: u64,
    pub etags: EtagStats,
    pub merge_bases: u64,
    pub attest_misses: u64,
    pub audit: u64,
    /// The database's pages, used and free, in bytes.
    pub file_bytes: u64,
    pub free_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct EtagStats {
    pub entries: u64,
    pub bytes: u64,
    pub ledger: u64,
    pub flow: u64,
    /// The least and most recent use, in milliseconds since the epoch.
    pub oldest_use: Option<i64>,
    pub newest_use: Option<i64>,
}

/// An etag entry, its body apart.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EtagEntry {
    pub scope: String,
    pub url: String,
    pub etag: String,
    pub updated_at: i64,
    pub last_used_at: i64,
    pub size_bytes: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct MergeBaseEntry {
    pub repo: String,
    pub base: String,
    pub head: String,
    pub merge_base: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AuditEntry {
    pub id: i64,
    pub at: i64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub summary: String,
    pub reason: String,
}

/// What a prune dropped: entries past the TTL, then over the cap.
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
pub struct Pruned {
    pub expired: usize,
    pub evicted: usize,
}

/// What a clear dropped.
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
pub struct Cleared {
    pub etags: usize,
    pub merge_bases: usize,
    pub attest_misses: usize,
}

fn count(conn: &Connection, sql: &str) -> rusqlite::Result<u64> {
    conn.query_row(sql, [], |r| r.get::<_, i64>(0))
        .map(|n| u64::try_from(n).unwrap_or(0))
}

fn etag_entry(r: &rusqlite::Row) -> rusqlite::Result<EtagEntry> {
    Ok(EtagEntry {
        scope: r.get(0)?,
        url: r.get(1)?,
        etag: r.get(2)?,
        updated_at: r.get(3)?,
        last_used_at: r.get(4)?,
        size_bytes: r.get(5)?,
    })
}

fn merge_base_entry(r: &rusqlite::Row) -> rusqlite::Result<MergeBaseEntry> {
    Ok(MergeBaseEntry {
        repo: r.get(0)?,
        base: r.get(1)?,
        head: r.get(2)?,
        merge_base: r.get(3)?,
        updated_at: r.get(4)?,
    })
}

/// Writes `audit`'s row for `action` on `target`, in `tx`.
fn record(
    tx: &Transaction,
    audit: &Audit,
    at: i64,
    action: &str,
    target: &str,
    summary: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO cache_audit (at, actor, action, target, summary, reason)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![at, audit.actor, action, target, summary, audit.reason],
    )
    .map(drop)
}

/// A change by hand: `f` in one immediate transaction, then its audit row,
/// both or neither.
fn audited<T>(
    conn: &mut Connection,
    audit: &Audit,
    action: &str,
    target: &str,
    f: impl Fn(&Transaction, i64) -> rusqlite::Result<(T, String)>,
) -> rusqlite::Result<T> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = now_ms();
    let (got, summary) = f(&tx, now)?;
    record(&tx, audit, now, action, target, &summary)?;
    tx.commit()?;
    Ok(got)
}

impl Cache {
    /// What the cache holds, and where.
    pub fn stats(&self) -> Result<Stats, CacheError> {
        let Limits { ttl, cap } = self.limits();
        let path = self.path().display().to_string();
        Ok(self.run(|conn| {
            let pragma = |name| {
                conn.pragma_query_value(None, name, |r| r.get::<_, i64>(0))
                    .map(|n| u64::try_from(n).unwrap_or(0))
            };
            let (page, pages, free) = (
                pragma("page_size")?,
                pragma("page_count")?,
                pragma("freelist_count")?,
            );
            let (oldest_use, newest_use) = conn.query_row(
                "SELECT min(last_used_at), max(last_used_at) FROM etags",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok(Stats {
                path: path.clone(),
                schema: conn.pragma_query_value(None, "user_version", |r| r.get(0))?,
                ttl_secs: ttl.as_secs(),
                cap_bytes: cap,
                etags: EtagStats {
                    entries: count(conn, "SELECT count(*) FROM etags")?,
                    bytes: count(conn, "SELECT bytes FROM etags_total")?,
                    ledger: count(conn, "SELECT count(*) FROM etags WHERE scope = 'ledger'")?,
                    flow: count(conn, "SELECT count(*) FROM etags WHERE scope = 'flow'")?,
                    oldest_use,
                    newest_use,
                },
                merge_bases: count(conn, "SELECT count(*) FROM merge_bases")?,
                attest_misses: count(conn, "SELECT count(*) FROM attest_misses")?,
                audit: count(conn, "SELECT count(*) FROM cache_audit")?,
                file_bytes: page * pages,
                free_bytes: page * free,
            })
        })?)
    }

    /// The etag entries, `scope`'s or all, most recently used first, at
    /// most `limit` of them.
    pub fn etag_entries(
        &self,
        scope: Option<Scope>,
        limit: u32,
    ) -> Result<Vec<EtagEntry>, CacheError> {
        let scope = scope.map(Scope::as_str);
        Ok(self.run(|conn| {
            conn.prepare(
                "SELECT scope, url, etag, updated_at, last_used_at, size_bytes FROM etags
                 WHERE ?1 IS NULL OR scope = ?1
                 ORDER BY last_used_at DESC, rowid DESC LIMIT ?2",
            )?
            .query_map(rusqlite::params![scope, limit], etag_entry)?
            .collect()
        })?)
    }

    /// `scope`'s entry for `url`, its body with it, without counting as a
    /// use.
    pub fn etag_entry(
        &self,
        scope: Scope,
        url: &str,
    ) -> Result<Option<(EtagEntry, Vec<u8>)>, CacheError> {
        Ok(self.run(|conn| {
            conn.query_row(
                "SELECT scope, url, etag, updated_at, last_used_at, size_bytes, body FROM etags
                 WHERE scope = ?1 AND url = ?2",
                [scope.as_str(), url],
                |r| Ok((etag_entry(r)?, r.get(6)?)),
            )
            .optional()
        })?)
    }

    /// The merge bases kept, most recent first, at most `limit` of them.
    pub fn merge_base_entries(&self, limit: u32) -> Result<Vec<MergeBaseEntry>, CacheError> {
        Ok(self.run(|conn| {
            conn.prepare(
                "SELECT repo, base, head, merge_base, updated_at FROM merge_bases
                 ORDER BY updated_at DESC LIMIT ?1",
            )?
            .query_map([limit], merge_base_entry)?
            .collect()
        })?)
    }

    /// The merge base kept for `base` and `head` in `repo`, as it's kept.
    pub fn merge_base_entry(
        &self,
        repo: &Repo,
        base: &str,
        head: &str,
    ) -> Result<Option<MergeBaseEntry>, CacheError> {
        commits(&[base, head])?;
        Ok(self.run(|conn| {
            conn.query_row(
                "SELECT repo, base, head, merge_base, updated_at FROM merge_bases
                 WHERE repo = ?1 AND base = ?2 AND head = ?3",
                [repo.canonical().as_str(), base, head],
                merge_base_entry,
            )
            .optional()
        })?)
    }

    /// The audit, newest first, at most `limit` rows.
    pub fn audit_entries(&self, limit: u32) -> Result<Vec<AuditEntry>, CacheError> {
        Ok(self.run(|conn| {
            conn.prepare(
                "SELECT id, at, actor, action, target, summary, reason FROM cache_audit
                 ORDER BY id DESC LIMIT ?1",
            )?
            .query_map([limit], |r| {
                Ok(AuditEntry {
                    id: r.get(0)?,
                    at: r.get(1)?,
                    actor: r.get(2)?,
                    action: r.get(3)?,
                    target: r.get(4)?,
                    summary: r.get(5)?,
                    reason: r.get(6)?,
                })
            })?
            .collect()
        })?)
    }

    /// Drops `scope`'s entry for `url`: its next read is asked in full.
    /// How many went, none or one, is audited either way.
    pub fn delete_etag(&self, scope: Scope, url: &str, audit: &Audit) -> Result<usize, CacheError> {
        let target = format!("etags {scope} {url}");
        Ok(self.run(|conn| {
            audited(conn, audit, "delete", &target, |tx, _| {
                let n = tx.execute(
                    "DELETE FROM etags WHERE scope = ?1 AND url = ?2",
                    [scope.as_str(), url],
                )?;
                Ok((n, format!("{n} etag entries deleted")))
            })
        })?)
    }

    /// Drops the merge base of `base` and `head` in `repo`, in any spelling
    /// of it: the next run that needs it asks GitHub. There's no setting
    /// one by hand: a merge base names a revision the ledger records, and
    /// only GitHub's answer is kept.
    pub fn delete_merge_base(
        &self,
        repo: &Repo,
        base: &str,
        head: &str,
        audit: &Audit,
    ) -> Result<usize, CacheError> {
        commits(&[base, head])?;
        let target = format!("merge_bases {repo} {base} {head}");
        Ok(self.run(|conn| {
            audited(conn, audit, "delete", &target, |tx, _| {
                let n = tx.execute(
                    "DELETE FROM merge_bases WHERE repo = ?1 AND base = ?2 AND head = ?3",
                    [repo.canonical().as_str(), base, head],
                )?;
                Ok((n, format!("{n} merge bases deleted")))
            })
        })?)
    }

    /// Prunes now, as upkeep does ([`Cache::upkeep`]), audited.
    pub fn prune(&self, audit: &Audit) -> Result<Pruned, CacheError> {
        let limits = self.limits();
        let pruned = self.run(|conn| {
            audited(conn, audit, "prune", "etags", |tx, now| {
                let pruned = super::prune_in(tx, now, limits)?;
                let Pruned { expired, evicted } = pruned;
                Ok((
                    pruned,
                    format!("{expired} expired and {evicted} evicted etag entries deleted"),
                ))
            })
        })?;
        self.vacuum();
        Ok(pruned)
    }

    /// Empties `table`, or all of them: never the audit, which records it.
    pub fn clear(&self, table: Table, audit: &Audit) -> Result<Cleared, CacheError> {
        let target = match table {
            Table::Etags => "etags",
            Table::MergeBases => "merge_bases",
            Table::AttestMisses => "attest_misses",
            Table::All => "etags merge_bases attest_misses",
        };
        let cleared = self.run(|conn| {
            audited(conn, audit, "clear", target, |tx, _| {
                let etags = if matches!(table, Table::Etags | Table::All) {
                    tx.execute("DELETE FROM etags", [])?
                } else {
                    0
                };
                let merge_bases = if matches!(table, Table::MergeBases | Table::All) {
                    tx.execute("DELETE FROM merge_bases", [])?
                } else {
                    0
                };
                let attest_misses = if matches!(table, Table::AttestMisses | Table::All) {
                    tx.execute("DELETE FROM attest_misses", [])?
                } else {
                    0
                };
                Ok((
                    Cleared {
                        etags,
                        merge_bases,
                        attest_misses,
                    },
                    format!(
                        "{etags} etag entries, {merge_bases} merge bases and {attest_misses} attest misses deleted"
                    ),
                ))
            })
        })?;
        self.vacuum();
        Ok(cleared)
    }

    /// Gives the free pages back to the file system: only upkeep.
    fn vacuum(&self) {
        _ = self.run(|conn| super::give_back(conn));
    }
}

/// Refuses what isn't a whole commit id.
fn commits(ids: &[&str]) -> Result<(), CacheError> {
    match ids.iter().find(|id| !is_commit(id)) {
        Some(id) => Err(CacheError::Refused(format!(
            "{id:?} isn't a whole commit id: 40 lowercase hex digits"
        ))),
        None => Ok(()),
    }
}
