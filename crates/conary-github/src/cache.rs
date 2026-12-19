//! What Conary keeps of GitHub's answers, to ask GitHub less: one SQLite
//! database, `cache.db`, in a directory of its own.
//!
//! - **etags**: each read's answer with the ETag it came with, sent back so
//!   GitHub answers 304, at no cost to the primary rate limit, when nothing
//!   changed ([`Etags`]). The ledger writer's and the flow's are apart by
//!   their [`Scope`], even in one database. An entry no read has used for
//!   [`Limits::ttl`] goes, and past [`Limits::cap`] bytes the least recently
//!   used go, both by an indexed delete: nothing is swept file by file.
//! - **merge_bases**: the merge base of two commits, which never changes
//!   ([`MergeBases`]). The repository is keyed without case, as GitHub names
//!   it.
//! - **attest_misses**: completed successful GitHub Actions check runs that
//!   cleanly failed CI attestation verification under a given tree and trust
//!   configuration, kept until [`Limits::ttl`] passes so repeat syncs skip
//!   repeating `job` and `artifacts` calls.
//! - **cache_audit**: what an operator changed by hand (`cn cache`), who,
//!   when and why. It's append-only: the database refuses to change or
//!   delete a row of it.
//!
//! It's only a cache. A database that's missing, isn't one, is damaged or
//! was made by another schema ([`SCHEMA`], its `user_version`, older or
//! newer alike) is made again empty, never failing what it serves; a read
//! it can't answer is a miss, asked of GitHub again, and losing it all
//! costs calls. A cache that can't be opened at all isn't used: its reader
//! asks every read in full ([`kept`]).
//!
//! The answers are of whatever the token can read, private repositories
//! included, so the directory is its reader's alone (mode 0700, made so if
//! it isn't), and it says it's a cache, as the cache-directory convention
//! has it ([`TAG`]), so a backup that honours the convention leaves it out.
//! The directory is `--cache-dir` (`CONARY_CACHE_DIR`) when one is given,
//! for a deployment to keep it apart from what's backed up, and otherwise
//! `cache` in its reader's own directory ([`Cache::dir`]).
//!
//! Every process that uses it, conaryd's passes side by side, `cn` beside
//! them and `cn cache` by hand, shares the one database: it's in WAL mode,
//! each change is one transaction, and a writer waits up to [`BUSY`] for
//! another.

use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use conary_core::private;
use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior};

mod admin;
mod attest;
mod bases;
mod etags;
#[cfg(test)]
mod tests;

pub use admin::{
    Audit, AuditEntry, CacheError, Cleared, EtagEntry, EtagStats, MergeBaseEntry, Pruned, Stats,
    Table,
};
pub(crate) use attest::trust_fingerprint;
pub use bases::MergeBases;
pub use etags::{Etags, Scope};

/// The database's file, in the cache's directory.
pub const DB: &str = "cache.db";

/// Cross-process advisory lockfile serializing database creation, WAL setup,
/// schema rebuilds, and damage-triggered recreation inside the cache directory.
const LOCK: &str = "cache.lock";

/// The cache's directory in its reader's own when none is given.
pub const DIR: &str = conary_core::layout::CACHE_DIR;

/// The schema this build reads and writes, kept as the database's
/// `user_version`. Any other is made again, empty.
pub const SCHEMA: i64 = 2;

/// How long a writer waits for another before its change is given up: a
/// read's is then a miss, an operator's an error.
pub const BUSY: Duration = Duration::from_secs(5);

/// The cache-directory tag (<https://bford.info/cachedir/>), which a backup
/// that honours the convention leaves the directory out for.
pub const TAG: &str = "CACHEDIR.TAG";

/// The tag's first line, the convention's signature, and what it says of
/// itself after.
const TAGGED: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by conary: GitHub's answers,\n\
# kept to ask on condition, all asked for again if lost.\n\
# For information about cache directory tags, see https://bford.info/cachedir/\n";

/// The convention's signature, which a tag's first line is.
#[cfg(test)]
pub(crate) const SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";

/// How long an etag entry is kept without a read, and how many bytes of
/// them are kept at most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// An entry no read has used for this long goes: a head's checks and
    /// statuses, once its PR has closed, are never asked about again.
    pub ttl: Duration,
    /// Past this many bytes (URL, ETag and body), the least recently used
    /// go until a tenth of it is free again.
    pub cap: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(14 * 24 * 3600),
            cap: 512 * 1024 * 1024,
        }
    }
}

impl Limits {
    fn ttl_ms(&self) -> i64 {
        i64::try_from(self.ttl.as_millis()).unwrap_or(i64::MAX)
    }

    fn cap_bytes(&self) -> i64 {
        i64::try_from(self.cap).unwrap_or(i64::MAX)
    }

    /// What's kept once the cap is passed: nine tenths of it, so one put
    /// over it doesn't evict at every put after.
    fn low_water(&self) -> i64 {
        self.cap_bytes() / 10 * 9
    }
}

/// The cache, open. Clones are the one database and connection.
#[derive(Clone)]
pub struct Cache {
    inner: Arc<Inner>,
}

struct Inner {
    dir: PathBuf,
    limits: Limits,
    db: Mutex<Db>,
}

/// The connection, and which file it opened: one removed or replaced under
/// a cache kept open is opened again at its next upkeep.
struct Db {
    conn: Connection,
    file: Option<(u64, u64)>,
}

/// The cache `opened` gave, or none when it couldn't be opened: `by` then
/// asks every read in full, and says so once on stderr, naming the cause by
/// its kind alone, never a path or what's in one.
pub fn kept(opened: io::Result<Cache>, by: &str) -> Option<Cache> {
    match opened {
        Ok(cache) => Some(cache),
        Err(e) => {
            eprintln!(
                "{by}: GitHub's answers aren't kept ({:?}): every read is asked in full",
                e.kind()
            );
            None
        }
    }
}

/// Milliseconds since the Unix epoch, as the cache's times are kept.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

impl Cache {
    /// The cache's directory: `given` (`--cache-dir`, `CONARY_CACHE_DIR`),
    /// or `cache` in `home`, its reader's own directory (the ledger's for
    /// its writer, the data directory for the flow). Never `home` itself,
    /// which the cache's tag would leave out of backups.
    pub fn dir(given: Option<&Path>, home: &Path) -> PathBuf {
        given.map_or_else(|| home.join(DIR), Path::to_path_buf)
    }

    /// The cache of a reader whose own directory is `home`, in [`Self::dir`].
    pub fn open_for(given: Option<&Path>, home: &Path) -> io::Result<Self> {
        Self::open(&Self::dir(given, home))
    }

    /// The cache in `dir`, with the default [`Limits`].
    pub fn open(dir: &Path) -> io::Result<Self> {
        Self::open_with(dir, Limits::default())
    }

    /// The cache in `dir`, made if it's missing, its reader's alone, tagged
    /// as a cache, its database made again if it can't be used as it is,
    /// and kept to `limits`. An error when it can't be: then it's not to be
    /// used.
    pub fn open_with(dir: &Path, limits: Limits) -> io::Result<Self> {
        ensure_dir(dir)?;
        let guard = CacheLock::acquire(dir)?;
        tag(dir)?;
        let db = connect_locked(&dir.join(DB)).map_err(ConnectError::into_io)?;
        drop(guard);
        let cache = Self {
            inner: Arc::new(Inner {
                dir: dir.to_path_buf(),
                limits,
                db: Mutex::new(db),
            }),
        };
        cache.upkeep();
        Ok(cache)
    }

    /// The cache's directory.
    pub fn directory(&self) -> &Path {
        &self.inner.dir
    }

    /// The database's file.
    pub fn path(&self) -> PathBuf {
        self.inner.dir.join(DB)
    }

    /// The limits it's kept to.
    pub fn limits(&self) -> Limits {
        self.inner.limits
    }

    /// `scope`'s answers.
    pub fn etags(&self, scope: Scope) -> Etags {
        Etags::new(self.clone(), scope)
    }

    /// Drops the etag entries past [`Limits::ttl`] and over [`Limits::cap`],
    /// and gives the pages they held back to the file system. A cache kept
    /// open for long, as conaryd's is, is kept so at each pass, and opened
    /// again first if its file was removed or replaced. It's only upkeep,
    /// so it fails nothing.
    pub fn upkeep(&self) {
        _ = self.prune_at(now_ms());
    }

    pub(crate) fn prune_at(&self, now: i64) -> rusqlite::Result<Pruned> {
        self.reopen_if_moved();
        let limits = self.inner.limits;
        self.run(|conn| prune(conn, now, limits))
    }

    /// Opens the database again when its file isn't the one the connection
    /// has: removed, or replaced (a heal by another process).
    fn reopen_if_moved(&self) {
        let path = self.path();
        let mut db = self.lock();
        if db.file != private::identity(&path)
            && let Ok(_guard) = CacheLock::acquire(&self.inner.dir)
            && let Ok(fresh) = connect_locked(&path)
        {
            *db = fresh;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Db> {
        self.inner.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `f` on the connection. When the database fails it for anything but
    /// waiting on another writer or a constraint, it's opened again (made
    /// again, if it's damaged) and `f` runs once more.
    pub(crate) fn run<T>(
        &self,
        f: impl Fn(&mut Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let mut db = self.lock();
        match f(&mut db.conn) {
            Err(e) if healable(&e) => {
                let path = self.path();
                let guard = CacheLock::acquire(&self.inner.dir).map_err(|io| {
                    rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                        Some(io.to_string()),
                    )
                })?;
                if damaged(&e) && private::identity(&path) == db.file {
                    remove(&path);
                }
                *db = connect_locked(&path).map_err(ConnectError::into_sqlite)?;
                drop(guard);
                f(&mut db.conn)
            }
            done => done,
        }
    }
}

#[cfg(test)]
impl Cache {
    /// The cache a test keeps where its ledger writer's is by default,
    /// `cache` in the ledger's directory `dir`.
    pub(crate) fn beside(dir: &Path) -> Self {
        Self::open(&dir.join(DIR)).expect("a test's cache")
    }
}

/// Puts the cache-directory tag in `dir`, unless one is there, which stays
/// as it is: written whole and renamed into place, never over another's.
fn tag(dir: &Path) -> io::Result<()> {
    let path = dir.join(TAG);
    if path.exists() {
        return Ok(());
    }
    let mut tmp = tempfile::Builder::new().prefix(".tag").tempfile_in(dir)?;
    tmp.write_all(TAGGED.as_bytes())?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(&path) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.error),
    }
}

/// Ensures `dir` exists as a real directory owned by the current effective uid
/// with mode `0700`, refusing symlinks and non-directories without modifying
/// directories already restricted to their owner (preserving bits such as the
/// sticky bit).
fn ensure_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "cache directory {} must be a directory, not a symlink",
                        dir.display()
                    ),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        Err(e) => return Err(e),
    }
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("cache directory {} must be a directory", dir.display()),
        ));
    }
    let euid = private::euid();
    if meta.uid() != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "cache directory {} is owned by uid {}, not this one ({euid})",
                dir.display(),
                meta.uid()
            ),
        ));
    }
    // Made by something else, or before, with a wider mode: it's this
    // reader's alone now. One that's already so is left as it is.
    if meta.permissions().mode() & 0o777 != 0o700 {
        fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Cross-process advisory exclusive lock on `<dir>/cache.lock`.
///
/// Each acquisition opens a fresh file description so Linux `flock(2)`
/// serializes both sibling threads in the same process and independent
/// processes during database creation, WAL transition, schema rebuilds, and
/// damage-triggered recreation.
struct CacheLock {
    file: fs::File,
}

impl CacheLock {
    fn acquire(dir: &Path) -> io::Result<Self> {
        let file = private::lock_file(&dir.join(LOCK))?;
        file.lock()?;
        Ok(Self { file })
    }
}

impl Drop for CacheLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

enum ConnectError {
    Io(io::Error),
    Sqlite(rusqlite::Error),
}

impl ConnectError {
    fn into_io(self) -> io::Error {
        match self {
            Self::Io(e) => e,
            Self::Sqlite(e) => io::Error::other(e),
        }
    }

    fn into_sqlite(self) -> rusqlite::Error {
        match self {
            Self::Io(e) => rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                Some(e.to_string()),
            ),
            Self::Sqlite(e) => e,
        }
    }
}

impl From<io::Error> for ConnectError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<rusqlite::Error> for ConnectError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

/// The database at `path`, ready: made again when it isn't one or is
/// damaged. Callers hold [`CacheLock`].
fn connect_locked(path: &Path) -> Result<Db, ConnectError> {
    let conn = match prepare(path) {
        Err(ConnectError::Sqlite(e)) if damaged(&e) => {
            remove(path);
            prepare(path)?
        }
        conn => conn?,
    };
    Ok(Db {
        conn,
        file: private::identity(path),
    })
}

/// Removes a database that can't be used, its journal and WAL with it.
fn remove(path: &Path) {
    for suffix in private::DB_SUFFIXES {
        _ = fs::remove_file(private::db_file(path, suffix));
    }
}

/// Whether `e` says the file isn't a database, or is a damaged one.
fn damaged(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

/// Whether opening the database again might help with `e`: not when it
/// was waiting on another writer, which waiting longer would, nor a
/// constraint, which is what was asked.
fn healable(e: &rusqlite::Error) -> bool {
    !matches!(
        e.sqlite_error_code(),
        None | Some(
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked | ErrorCode::ConstraintViolation
        )
    )
}

/// Opens the database at `path` with the cache's settings, made again in
/// place when its schema isn't [`SCHEMA`]. Callers hold [`CacheLock`].
fn prepare(path: &Path) -> Result<Connection, ConnectError> {
    if !private::own_db_files(path)? {
        match private::create_file(path) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
            _ => {}
        }
        // Another opener may have made it first: whichever did, it's checked
        // as any other.
        private::own_db_files(path)?;
    }
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // First, so everything after waits for another writer.
    conn.busy_timeout(BUSY)?;
    // Only transition to WAL when needed: switching from a rollback journal
    // takes an exclusive lock, whereas reading journal_mode on an already-WAL
    // database takes no write lock and never contends with active writers.
    let mode: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        // Before any table, so a new file gives pages back as they free.
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        // A file system without shared memory keeps its rollback journal: the
        // cache works the same, its readers waiting on its writers.
        let _: String = conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    if !current(&conn)? {
        rebuild(&mut conn)?;
    }
    private::tighten(path)?;
    Ok(conn)
}

/// The tables this schema has.
const TABLES: [&str; 5] = [
    "etags",
    "etags_total",
    "merge_bases",
    "attest_misses",
    "cache_audit",
];

/// Whether the database is this schema's, every table of it there.
fn current(conn: &Connection) -> rusqlite::Result<bool> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version != SCHEMA {
        return Ok(false);
    }
    let tables: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name IN (?1, ?2, ?3, ?4, ?5)",
        TABLES,
        |r| r.get(0),
    )?;
    Ok(tables == 5)
}

/// Makes the database this schema's, empty, unless another process did
/// while this one waited: every table dropped and made again in one
/// transaction, so another process's open connection sees the old schema
/// or the new, never the file gone from under it.
fn rebuild(conn: &mut Connection) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !current(&tx)? {
        let tables: Vec<String> = tx
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for table in tables {
            tx.execute_batch(&format!(
                "DROP TABLE IF EXISTS \"{}\"",
                table.replace('"', "\"\"")
            ))?;
        }
        tx.execute_batch(SCHEMA_SQL)?;
        tx.pragma_update(None, "user_version", SCHEMA)?;
    }
    tx.commit()?;
    // A file made before auto_vacuum was asked for gives no pages back
    // until it's vacuumed: it's empty now, so that's quick.
    let vacuum: i64 = conn.pragma_query_value(None, "auto_vacuum", |r| r.get(0))?;
    if vacuum != 2 {
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        conn.execute_batch("VACUUM")?;
    }
    Ok(())
}

/// Drops the etag entries no read has used within the TTL, then the least
/// recently used while they're over the cap, and gives the freed pages
/// back. Skips acquiring a write lock when nothing is expired or over cap.
fn prune(conn: &mut Connection, now: i64, limits: Limits) -> rusqlite::Result<Pruned> {
    if !needs_prune(conn, now, limits)? {
        return Ok(Pruned::default());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let pruned = prune_in(&tx, now, limits)?;
    tx.commit()?;
    if pruned.expired + pruned.evicted > 0 {
        give_back(conn)?;
    }
    Ok(pruned)
}

/// Whether any etag or attest_miss entry is past the TTL or the total exceeds the cap.
fn needs_prune(conn: &Connection, now: i64, limits: Limits) -> rusqlite::Result<bool> {
    let since = now.saturating_sub(limits.ttl_ms());
    let expired: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM etags WHERE last_used_at < ?1)
             OR EXISTS(SELECT 1 FROM attest_misses WHERE checked_at < ?1)",
        [since],
        |r| r.get(0),
    )?;
    if expired {
        return Ok(true);
    }
    let total: i64 = conn.query_row("SELECT bytes FROM etags_total", [], |r| r.get(0))?;
    Ok(total > limits.cap_bytes())
}

/// Gives every free page back to the file system. The pragma frees a page
/// at each step, so it's stepped to its end.
pub(crate) fn give_back(conn: &Connection) -> rusqlite::Result<()> {
    let mut vacuum = conn.prepare("PRAGMA incremental_vacuum")?;
    let mut freed = vacuum.query([])?;
    while freed.next()?.is_some() {}
    Ok(())
}

/// [`prune`]'s deletes, in a transaction already begun.
fn prune_in(conn: &Connection, now: i64, limits: Limits) -> rusqlite::Result<Pruned> {
    let since = now.saturating_sub(limits.ttl_ms());
    let expired = conn.execute("DELETE FROM etags WHERE last_used_at < ?1", [since])?
        + conn.execute("DELETE FROM attest_misses WHERE checked_at < ?1", [since])?;
    let evicted = evict(conn, limits)?;
    Ok(Pruned { expired, evicted })
}

/// Over the cap, drops the least recently used etag entries until what's
/// left is within nine tenths of it.
fn evict(conn: &Connection, limits: Limits) -> rusqlite::Result<usize> {
    let total: i64 = conn.query_row("SELECT bytes FROM etags_total", [], |r| r.get(0))?;
    if total <= limits.cap_bytes() {
        return Ok(0);
    }
    conn.execute(
        "DELETE FROM etags WHERE rowid IN (
            SELECT rowid FROM (
                SELECT rowid, sum(size_bytes) OVER (ORDER BY last_used_at DESC, rowid DESC) AS kept
                FROM etags
            ) WHERE kept > ?1
        )",
        [limits.low_water()],
    )
}

/// A SHA's check, as a column's.
macro_rules! sha {
    ($col:literal) => {
        concat!(
            "CHECK (length(",
            $col,
            ") = 40 AND ",
            $col,
            " NOT GLOB '*[^0-9a-f]*')"
        )
    };
}

/// The schema, [`SCHEMA`]. An entry's size is its URL's, ETag's and
/// body's bytes, checked so, and their total is kept by triggers, so the
/// cap is checked without reading every entry. The body is last, so the
/// LRU index and the TTL's delete never read it.
const SCHEMA_SQL: &str = concat!(
    "CREATE TABLE etags (
        scope TEXT NOT NULL CHECK (scope IN ('ledger', 'flow')),
        url TEXT NOT NULL,
        etag TEXT NOT NULL,
        updated_at INTEGER NOT NULL,
        last_used_at INTEGER NOT NULL,
        size_bytes INTEGER NOT NULL
            CHECK (size_bytes = length(CAST(url AS BLOB)) + length(CAST(etag AS BLOB)) + length(body)),
        body BLOB NOT NULL,
        PRIMARY KEY (scope, url)
    );
    CREATE INDEX etags_lru ON etags (last_used_at, size_bytes);
    CREATE TABLE etags_total (id INTEGER PRIMARY KEY CHECK (id = 1), bytes INTEGER NOT NULL);
    INSERT INTO etags_total (id, bytes) VALUES (1, 0);
    CREATE TRIGGER etags_added AFTER INSERT ON etags BEGIN
        UPDATE etags_total SET bytes = bytes + NEW.size_bytes WHERE id = 1;
    END;
    CREATE TRIGGER etags_resized AFTER UPDATE OF size_bytes ON etags BEGIN
        UPDATE etags_total SET bytes = bytes - OLD.size_bytes + NEW.size_bytes WHERE id = 1;
    END;
    CREATE TRIGGER etags_removed AFTER DELETE ON etags BEGIN
        UPDATE etags_total SET bytes = bytes - OLD.size_bytes WHERE id = 1;
    END;
    CREATE TABLE merge_bases (
        repo TEXT NOT NULL COLLATE NOCASE,
        base TEXT NOT NULL ",
    sha!("base"),
    ",
        head TEXT NOT NULL ",
    sha!("head"),
    ",
        merge_base TEXT NOT NULL ",
    sha!("merge_base"),
    ",
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (repo, head, base)
    ) WITHOUT ROWID;
    CREATE TABLE attest_misses (
        repo TEXT NOT NULL COLLATE NOCASE,
        check_run_id INTEGER NOT NULL,
        tree TEXT NOT NULL ",
    sha!("tree"),
    ",
        trust_hash TEXT NOT NULL,
        checked_at INTEGER NOT NULL,
        PRIMARY KEY (repo, check_run_id, tree, trust_hash)
    ) WITHOUT ROWID;
    CREATE INDEX attest_misses_checked ON attest_misses (checked_at);
    CREATE TABLE cache_audit (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        at INTEGER NOT NULL,
        actor TEXT NOT NULL,
        action TEXT NOT NULL,
        target TEXT NOT NULL,
        summary TEXT NOT NULL,
        reason TEXT NOT NULL
    );
    CREATE TRIGGER cache_audit_unchanged BEFORE UPDATE ON cache_audit BEGIN
        SELECT RAISE(ABORT, 'the cache audit is append-only');
    END;
    CREATE TRIGGER cache_audit_undeleted BEFORE DELETE ON cache_audit BEGIN
        SELECT RAISE(ABORT, 'the cache audit is append-only');
    END;"
);
