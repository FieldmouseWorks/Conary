//! The flow's operational database, `flow.db` in its data directory: the
//! webhook deliveries already taken ([`Receiver`](super::Receiver)) and the
//! mailbox of repositories whose passes run ([`Queue`](super::Queue)).
//!
//! It's the flow's truth, not a cache: nothing here is ever made again
//! empty. A database this build can't read (a newer schema, a missing
//! table, a file that isn't one) is refused, untouched, and so is one whose
//! file, sidecar or lock isn't this uid's own regular file. It's never
//! tagged as a cache, so a backup keeps it.
//!
//! - **deliveries**: each delivery's ID and when it expires, a day after it
//!   came: a redelivery within the day is taken once. Expired ones go in
//!   batches by an indexed delete ([`deliveries`]).
//! - **mailbox_repos**, **waits**, **status_events**, **failures**,
//!   **mailbox_global**: the mailbox, read and written whole in each of the
//!   queue's transactions ([`mailbox`]); **owned_statuses**, the statuses
//!   the flow posted, are asked of one at a time.
//! - **audit**: what was changed by hand (`cn flow db`) or imported, who,
//!   when and why. It's append-only: the database refuses to change or
//!   delete a row of it.
//!
//! conaryd's worker and its webhook listener each keep a connection, and
//! `cn flow db` opens its own beside them: every change is one `IMMEDIATE`
//! transaction, in WAL mode with `synchronous = FULL`, and a writer waits
//! up to [`BUSY`] for another.
//!
//! What came before it, `events.json` and `deliveries.json`, is imported
//! once as it's first opened ([`legacy`]), and `cn flow export-legacy`
//! writes them back for a conaryd from before it.

use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use conary_core::private;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};

pub(crate) mod admin;
pub(crate) mod deliveries;
pub(crate) mod legacy;
pub(crate) mod mailbox;

pub use admin::{AuditEntry, Checkpoint, Counts, FlowDb, Status, Why};
pub use legacy::{Exported, LegacyDeliveries, LegacyMailbox};

/// The database's file, in the flow's data directory.
pub const DB: &str = "flow.db";

/// The schema this build reads and writes, kept as the database's
/// `user_version`. A newer one is refused; an older one is brought up to
/// it, step by step.
pub const SCHEMA: i64 = 1;

/// How long a writer waits for another before its change fails.
pub const BUSY: Duration = Duration::from_secs(5);

/// The worker's lock, in the data directory: one conaryd's worker at a
/// time runs a data directory's mailbox, and `cn flow export-legacy` and
/// `cn flow db mailbox unstick-running` run only while none does. It keeps
/// the name a conaryd before `flow.db` took, so the two never run one data
/// directory at once.
pub const LOCK: &str = "events.lock";

/// A file in the data directory's `flow` the worker watches, as it does
/// the machine's pause: `cn flow db` touches it after a change that may let
/// a pass start sooner, so a sleeping worker looks at the mailbox again.
pub const NUDGE: &str = "mailbox.nudge";

/// The tables of [`SCHEMA`].
const TABLES: [&str; 9] = [
    "schema_meta",
    "deliveries",
    "mailbox_repos",
    "mailbox_global",
    "waits",
    "status_events",
    "owned_statuses",
    "failures",
    "audit",
];

/// Why the flow's database couldn't do what was asked.
#[derive(Debug)]
pub enum FlowDbError {
    /// The database failed it: nothing was changed.
    Sqlite(rusqlite::Error),
    /// A file of it couldn't be read or written.
    Io(io::Error),
    /// What was asked can't be, or the database can't be used as it is:
    /// nothing was changed.
    Refused(String),
}

impl FlowDbError {
    /// Whether it was refused before anything was tried.
    pub fn refused(&self) -> bool {
        matches!(self, Self::Refused(_))
    }
}

impl std::fmt::Display for FlowDbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "flow.db: {e}"),
            Self::Io(e) => write!(f, "flow.db: {e}"),
            Self::Refused(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for FlowDbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::Refused(_) => None,
        }
    }
}

impl From<rusqlite::Error> for FlowDbError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

impl From<io::Error> for FlowDbError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, FlowDbError>;

/// `value`, as SQLite keeps an integer: refused, never wrapped, past
/// `i64::MAX`.
pub(crate) fn int(value: u64, what: &str) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| FlowDbError::Refused(format!("{what} {value} is past what flow.db keeps")))
}

/// An integer SQLite kept, as the `u64` it was: refused when it's negative.
pub(crate) fn uint(value: i64, what: &str) -> Result<u64> {
    u64::try_from(value)
        .map_err(|_| FlowDbError::Refused(format!("flow.db holds a negative {what}: {value}")))
}

/// How a caller opens the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Open {
    /// conaryd's worker and listener: the data directory and database are
    /// made when missing, and what came before imported.
    Create,
    /// `cn flow db` and `cn flow export-legacy`: refused when there's no
    /// database, so a mistyped directory isn't made one.
    Existing,
}

/// The data directory `data`, made (mode 0700) when it's missing. It must
/// be a directory this uid owns that no one else may write in, since the
/// database's files are checked there by name before SQLite opens them.
pub(crate) fn prepare_dir(data: &Path, how: Open) -> Result<()> {
    if how == Open::Create {
        DirBuilder::new().recursive(true).mode(0o700).create(data)?;
    }
    let meta = match fs::metadata(data) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(FlowDbError::Refused(format!(
                "no flow data directory at {}: check --data",
                data.display()
            )));
        }
        meta => meta?,
    };
    let euid = private::euid();
    if !meta.is_dir() {
        return Err(FlowDbError::Refused(format!(
            "{} isn't a directory",
            data.display()
        )));
    }
    if meta.uid() != euid {
        return Err(FlowDbError::Refused(format!(
            "the flow's data directory {} is owned by uid {}, not this one ({euid}): run as its owner",
            data.display(),
            meta.uid()
        )));
    }
    if meta.permissions().mode() & 0o022 != 0 {
        return Err(FlowDbError::Refused(format!(
            "the flow's data directory {} may be written by others than its owner (mode {:o}): \
             make it 0700 or 0750",
            data.display(),
            meta.permissions().mode() & 0o7777
        )));
    }
    Ok(())
}

/// The database in `data`, open and at [`SCHEMA`]: made when `how` is
/// [`Open::Create`] and it's missing, with what came before imported into
/// it ([`legacy::import`]). Refused when it's newer than this build, isn't
/// a flow database, or a file of it isn't this uid's own.
pub(crate) fn connect(data: &Path, how: Open) -> Result<Connection> {
    prepare_dir(data, how)?;
    let path = data.join(DB);
    if !private::own_db_files(&path)? {
        if how == Open::Existing {
            return Err(FlowDbError::Refused(format!(
                "no {DB} in {}: conaryd makes it as it starts; check --data",
                data.display()
            )));
        }
        match private::create_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
            _ => {}
        }
        // Another opener may have made it first: whichever did, it's
        // checked as any other.
        private::own_db_files(&path)?;
    }
    let mut conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // First, so everything after waits for another writer.
    conn.busy_timeout(BUSY)?;
    // Read before anything is written, so a newer database is left as it
    // is.
    newer(&conn, &path)?;
    // Before any table, so a new file gives pages back as they free.
    conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    // A file system without shared memory keeps its rollback journal: it's
    // as durable, its readers waiting on its writers.
    let _: String = conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    migrate(&mut conn, &path)?;
    private::tighten(&path)?;
    if how == Open::Create {
        legacy::import(data, &mut conn)?;
    }
    Ok(conn)
}

/// Refuses a database whose schema is newer than this build's.
fn newer(conn: &Connection, path: &Path) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version > SCHEMA {
        return Err(FlowDbError::Refused(format!(
            "{} is schema {version}, newer than this conary's {SCHEMA}: run the conary that \
             wrote it (its `cn flow export-legacy` writes the files a conary from before \
             flow.db reads)",
            path.display()
        )));
    }
    Ok(())
}

/// Brings the database to [`SCHEMA`] one step at a time, in one
/// transaction, unless another opener did while this one waited; then
/// checks every table of it is there.
fn migrate(conn: &mut Connection, path: &Path) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    newer(&tx, path)?;
    let mut version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    while version < SCHEMA {
        match version {
            0 => {
                let tables: i64 = tx.query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
                    [],
                    |r| r.get(0),
                )?;
                if tables != 0 {
                    return Err(FlowDbError::Refused(format!(
                        "{} isn't a flow database: it has tables and no schema version",
                        path.display()
                    )));
                }
                tx.execute_batch(SCHEMA_1)?;
            }
            other => {
                return Err(FlowDbError::Refused(format!(
                    "{} is schema {other}, which no conary wrote",
                    path.display()
                )));
            }
        }
        version += 1;
        tx.pragma_update(None, "user_version", version)?;
    }
    for table in TABLES {
        let there: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1",
                [table],
                |r| r.get(0),
            )
            .optional()?;
        if there.is_none() {
            return Err(FlowDbError::Refused(format!(
                "{} is damaged: its table {table} is missing",
                path.display()
            )));
        }
    }
    tx.commit()?;
    Ok(())
}

/// What `PRAGMA wal_checkpoint(TRUNCATE)` came to: whether a reader or
/// writer kept it from finishing, the log's frames, and how many of them
/// are in the database now.
pub(crate) fn checkpoint(conn: &Connection) -> rusqlite::Result<(bool, i64, i64)> {
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
        Ok((r.get::<_, i64>(0)? != 0, r.get(1)?, r.get(2)?))
    })
}

/// Gives every free page back to the file system. The pragma frees a page
/// at each step, so it's stepped to its end.
pub(crate) fn give_back(conn: &Connection) -> rusqlite::Result<()> {
    let mut vacuum = conn.prepare("PRAGMA incremental_vacuum")?;
    let mut freed = vacuum.query([])?;
    while freed.next()?.is_some() {}
    Ok(())
}

/// The size of the database's file with `suffix`, or 0 when there's none.
pub(crate) fn size(data: &Path, suffix: &str) -> u64 {
    fs::symlink_metadata(private::db_file(&data.join(DB), suffix)).map_or(0, |m| m.len())
}

/// The worker's lock on a data directory ([`LOCK`]), held until it's
/// dropped.
pub(crate) struct WorkerLock(File);

impl WorkerLock {
    /// Takes it, or refuses at once when another holds it.
    pub(crate) fn take(data: &Path) -> Result<Self> {
        let file = private::lock_file(&data.join(LOCK))?;
        match file.try_lock() {
            Ok(()) => Ok(Self(file)),
            Err(fs::TryLockError::WouldBlock) => Err(FlowDbError::Refused(format!(
                "a flow worker (conaryd) holds {}'s mailbox: stop it first",
                data.display()
            ))),
            Err(fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    #[cfg(test)]
    pub(crate) fn duplicate(&self) -> File {
        self.0.try_clone().unwrap()
    }
}

impl Drop for WorkerLock {
    fn drop(&mut self) {
        // Closing alone leaves a lock alive in duplicated or inherited file
        // descriptions: a worker's job inherits one.
        let _ = self.0.unlock();
    }
}

/// Touches the worker's [`NUDGE`] in `data`'s `flow`, so a worker asleep
/// looks at the mailbox again.
pub(crate) fn nudge(data: &Path) -> io::Result<()> {
    let flow = data.join("flow");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&flow)?;
    // Opened for writing and closed: that's what the watch sees.
    drop(private::lock_file(&flow.join(NUDGE))?);
    Ok(())
}

/// The path of the database in `data`.
pub fn path(data: &Path) -> PathBuf {
    data.join(DB)
}

/// The schema, version 1. Every time is in Unix seconds; a repository is
/// keyed without case, as GitHub names it, and kept as the mailbox
/// lowercased it.
const SCHEMA_1: &str = "
    CREATE TABLE schema_meta (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    ) WITHOUT ROWID;
    CREATE TABLE deliveries (
        delivery_id TEXT PRIMARY KEY,
        received_at INTEGER NOT NULL,
        expires_at INTEGER NOT NULL
    ) WITHOUT ROWID;
    CREATE INDEX deliveries_expires_at ON deliveries (expires_at);
    -- A repository the mailbox knows of: its dirty bit, whether a pass of
    -- it runs, its recovery after a failed pass, and whether it keeps
    -- bookings and failure counts (perhaps none), as every repository whose
    -- pass has finished does.
    CREATE TABLE mailbox_repos (
        repo TEXT PRIMARY KEY COLLATE NOCASE,
        pending INTEGER NOT NULL DEFAULT 0 CHECK (pending IN (0, 1)),
        running INTEGER NOT NULL DEFAULT 0 CHECK (running IN (0, 1)),
        recovery_at INTEGER,
        recovery_attempts INTEGER NOT NULL DEFAULT 0 CHECK (recovery_attempts >= 0),
        has_waits INTEGER NOT NULL DEFAULT 0 CHECK (has_waits IN (0, 1)),
        has_failures INTEGER NOT NULL DEFAULT 0 CHECK (has_failures IN (0, 1))
    ) WITHOUT ROWID;
    CREATE TABLE mailbox_global (
        key TEXT PRIMARY KEY CHECK (key IN ('limited', 'machine_pause')),
        value_json TEXT NOT NULL
    ) WITHOUT ROWID;
    CREATE TABLE waits (
        repo TEXT NOT NULL COLLATE NOCASE,
        pr INTEGER NOT NULL CHECK (pr >= 0),
        wake_at INTEGER NOT NULL,
        PRIMARY KEY (repo, pr)
    ) WITHOUT ROWID;
    CREATE INDEX waits_wake_at ON waits (wake_at);
    CREATE TABLE status_events (
        repo TEXT NOT NULL COLLATE NOCASE,
        status_id INTEGER NOT NULL CHECK (status_id >= 0),
        PRIMARY KEY (repo, status_id)
    ) WITHOUT ROWID;
    CREATE TABLE owned_statuses (
        repo TEXT NOT NULL COLLATE NOCASE,
        status_id INTEGER NOT NULL CHECK (status_id >= 0),
        expires_at INTEGER NOT NULL,
        PRIMARY KEY (repo, status_id)
    ) WITHOUT ROWID;
    CREATE INDEX owned_statuses_expires_at ON owned_statuses (repo, expires_at);
    CREATE TABLE failures (
        repo TEXT NOT NULL COLLATE NOCASE,
        pr INTEGER NOT NULL CHECK (pr >= 0),
        count INTEGER NOT NULL CHECK (count >= 0),
        PRIMARY KEY (repo, pr)
    ) WITHOUT ROWID;
    CREATE TABLE audit (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        at INTEGER NOT NULL,
        actor TEXT NOT NULL,
        action TEXT NOT NULL,
        detail TEXT NOT NULL,
        why TEXT NOT NULL
    );
    CREATE TRIGGER audit_unchanged BEFORE UPDATE ON audit BEGIN
        SELECT RAISE(ABORT, 'the flow audit is append-only');
    END;
    CREATE TRIGGER audit_undeleted BEFORE DELETE ON audit BEGIN
        SELECT RAISE(ABORT, 'the flow audit is append-only');
    END;
";
