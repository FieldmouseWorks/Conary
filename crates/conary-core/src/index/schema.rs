//! SQLite schema, pragmas, metadata, and storage helpers for `ledger-index.db`.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use ed25519_dalek::VerifyingKey;
use rusqlite::{Connection, OptionalExtension, params};

use crate::id::OpId;
use crate::ledger::Status;
use crate::log;

/// Current SQLite schema version stored in `PRAGMA user_version`.
/// Any mismatch (lower or higher) triggers a clean rebuild from `ops.jsonl`.
pub const SCHEMA_VERSION: i64 = 2;

/// Busy timeout for SQLite WAL contention (5 seconds).
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Bounded SQLite page cache (~8 MiB, negative value = KiB).
const CACHE_SIZE_KIB: i64 = -8000;

/// File identity stamp: `(ino, len, ctime, ctime_nsec)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub ino: u64,
    pub len: u64,
    pub ctime: i64,
    pub ctime_nsec: i64,
}

/// Combined stamp of `ops.jsonl`, `anchor` and `manifest.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub log: Option<FileStamp>,
    pub anchor: Option<FileStamp>,
    pub manifest: Option<FileStamp>,
}

pub(crate) fn stamp(ledger_dir: &Path) -> Stamp {
    let read = |path: std::path::PathBuf| {
        fs::metadata(path).ok().map(|m| FileStamp {
            ino: m.ino(),
            len: m.len(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        })
    };
    Stamp {
        log: read(log::log_path(ledger_dir)),
        anchor: read(log::anchor_path(ledger_dir)),
        manifest: read(log::manifest_path(ledger_dir)),
    }
}

/// Hex-encoded 32-byte verifying key stored in `meta.verifying_key`.
pub(crate) fn verifying_key_hex(key: &VerifyingKey) -> String {
    key.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// Metadata row (`meta` table, `id = 1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Meta {
    pub verifying_key: String,
    pub stamp: Stamp,
    /// Byte offset of the last complete `\n`-terminated line verified.
    pub log_len: u64,
    /// `true` unless the last indexed op was complete without a trailing `\n`.
    pub log_whole: bool,
    /// BLAKE3 digest over bytes `0..log_len` of `ops.jsonl`.
    pub prefix_blake3: [u8; 32],
    /// The last op sealed, which `ops.jsonl`'s first comes after: `0` and
    /// `None` before the first rotation.
    pub base_seq: u64,
    pub base_op_id: Option<OpId>,
    pub head_seq: u64,
    pub head_op_id: Option<OpId>,
    pub anchor_seq: Option<u64>,
    pub anchor_op_id: Option<OpId>,
    pub complete: bool,
}

pub(crate) use crate::ledger::snapshot::StoredLanding;

pub(crate) fn status_str(status: Status) -> &'static str {
    match status {
        Status::Open => "open",
        Status::Closed => "closed",
        Status::Landed => "landed",
        Status::Reverted => "reverted",
    }
}

/// Applies the index's required SQLite pragmas on an open connection.
pub(crate) fn apply_pragmas(conn: &Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let _: String = conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "cache_size", CACHE_SIZE_KIB)?;
    Ok(())
}

/// Tables required in a valid schema.
const REQUIRED_TABLES: [&str; 11] = [
    "meta",
    "ops",
    "changes",
    "revisions",
    "evidence",
    "classes",
    "degradations",
    "trains",
    "candidates",
    "outside",
    "intent_fts",
];

/// Checks whether `conn` has `user_version == SCHEMA_VERSION`, all required
/// tables, and the `candidates_red_alone` partial index.
pub(crate) fn has_current_schema(conn: &Connection) -> rusqlite::Result<bool> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version != SCHEMA_VERSION {
        return Ok(false);
    }
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name IN \
         (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        REQUIRED_TABLES,
        |r| r.get(0),
    )?;
    if count != REQUIRED_TABLES.len() as i64 {
        return Ok(false);
    }
    let has_red_alone_index: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type = 'index' AND name = 'candidates_red_alone'",
        [],
        |r| r.get(0),
    )?;
    Ok(has_red_alone_index == 1)
}

/// Creates all tables and indexes and sets `PRAGMA user_version`.
pub(crate) fn create_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA_SQL)?;
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

/// Empties all data tables inside an existing transaction (preserving schema).
pub(crate) fn clear_tables(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "DELETE FROM intent_fts;
         DELETE FROM degradations;
         DELETE FROM classes;
         DELETE FROM evidence;
         DELETE FROM revisions;
         DELETE FROM changes;
         DELETE FROM candidates;
         DELETE FROM trains;
         DELETE FROM outside;
         DELETE FROM ops;
         DELETE FROM meta;",
    )
}

/// Reads the singleton `meta` row if present and well-formed.
pub(crate) fn read_meta(conn: &Connection) -> rusqlite::Result<Option<Meta>> {
    let row = conn
        .query_row(
            "SELECT verifying_key,
                    log_ino, log_file_len, log_ctime, log_ctime_nsec,
                    anchor_ino, anchor_len, anchor_ctime, anchor_ctime_nsec,
                    log_len, log_whole, prefix_blake3,
                    head_seq, head_op_id, anchor_seq, anchor_op_id, complete,
                    manifest_ino, manifest_len, manifest_ctime, manifest_ctime_nsec,
                    base_seq, base_op_id
             FROM meta WHERE id = 1",
            [],
            |r| {
                let verifying_key: String = r.get(0)?;
                let log_ino: Option<i64> = r.get(1)?;
                let log_file_len: Option<i64> = r.get(2)?;
                let log_ctime: Option<i64> = r.get(3)?;
                let log_ctime_nsec: Option<i64> = r.get(4)?;
                let anchor_ino: Option<i64> = r.get(5)?;
                let anchor_len: Option<i64> = r.get(6)?;
                let anchor_ctime: Option<i64> = r.get(7)?;
                let anchor_ctime_nsec: Option<i64> = r.get(8)?;
                let log_len: i64 = r.get(9)?;
                let log_whole: i64 = r.get(10)?;
                let prefix_vec: Vec<u8> = r.get(11)?;
                let head_seq: i64 = r.get(12)?;
                let head_op_id: Option<String> = r.get(13)?;
                let anchor_seq: Option<i64> = r.get(14)?;
                let anchor_op_id: Option<String> = r.get(15)?;
                let complete: i64 = r.get(16)?;
                let manifest_cols: (Option<i64>, Option<i64>, Option<i64>, Option<i64>) =
                    (r.get(17)?, r.get(18)?, r.get(19)?, r.get(20)?);
                let base: (i64, Option<String>) = (r.get(21)?, r.get(22)?);
                Ok((
                    verifying_key,
                    (log_ino, log_file_len, log_ctime, log_ctime_nsec),
                    (anchor_ino, anchor_len, anchor_ctime, anchor_ctime_nsec),
                    log_len,
                    log_whole,
                    prefix_vec,
                    head_seq,
                    head_op_id,
                    anchor_seq,
                    anchor_op_id,
                    complete,
                    manifest_cols,
                    base,
                ))
            },
        )
        .optional()?;
    let Some((
        verifying_key,
        log_cols,
        anchor_cols,
        log_len,
        log_whole,
        prefix_vec,
        head_seq,
        head_op_id,
        anchor_seq,
        anchor_op_id,
        complete,
        manifest_cols,
        (base_seq, base_op_id),
    )) = row
    else {
        return Ok(None);
    };
    let Ok(prefix_blake3): Result<[u8; 32], _> = prefix_vec.try_into() else {
        return Ok(None);
    };
    let to_stamp = |cols: (Option<i64>, Option<i64>, Option<i64>, Option<i64>)| match cols {
        (Some(ino), Some(len), Some(ctime), Some(ctime_nsec)) => Some(FileStamp {
            ino: ino as u64,
            len: len as u64,
            ctime,
            ctime_nsec,
        }),
        _ => None,
    };
    let parse_op = |s: Option<String>| -> Option<Option<OpId>> {
        match s {
            None => Some(None),
            Some(text) => text.parse().ok().map(Some),
        }
    };
    let Some(head_op_id) = parse_op(head_op_id) else {
        return Ok(None);
    };
    let Some(anchor_op_id) = parse_op(anchor_op_id) else {
        return Ok(None);
    };
    let Some(base_op_id) = parse_op(base_op_id) else {
        return Ok(None);
    };
    Ok(Some(Meta {
        verifying_key,
        stamp: Stamp {
            log: to_stamp(log_cols),
            anchor: to_stamp(anchor_cols),
            manifest: to_stamp(manifest_cols),
        },
        log_len: u64::try_from(log_len).unwrap_or(0),
        log_whole: log_whole != 0,
        prefix_blake3,
        base_seq: u64::try_from(base_seq).unwrap_or(0),
        base_op_id,
        head_seq: u64::try_from(head_seq).unwrap_or(0),
        head_op_id,
        anchor_seq: anchor_seq.and_then(|s| u64::try_from(s).ok()),
        anchor_op_id,
        complete: complete == 1,
    }))
}

/// Writes or updates the singleton `meta` row.
pub(crate) fn write_meta(conn: &Connection, meta: &Meta) -> rusqlite::Result<()> {
    let (log_ino, log_file_len, log_ctime, log_ctime_nsec) = match meta.stamp.log {
        Some(s) => (
            Some(s.ino as i64),
            Some(s.len as i64),
            Some(s.ctime),
            Some(s.ctime_nsec),
        ),
        None => (None, None, None, None),
    };
    let (anchor_ino, anchor_len, anchor_ctime, anchor_ctime_nsec) = match meta.stamp.anchor {
        Some(s) => (
            Some(s.ino as i64),
            Some(s.len as i64),
            Some(s.ctime),
            Some(s.ctime_nsec),
        ),
        None => (None, None, None, None),
    };
    let (manifest_ino, manifest_len, manifest_ctime, manifest_ctime_nsec) =
        match meta.stamp.manifest {
            Some(s) => (
                Some(s.ino as i64),
                Some(s.len as i64),
                Some(s.ctime),
                Some(s.ctime_nsec),
            ),
            None => (None, None, None, None),
        };
    conn.execute(
        "INSERT INTO meta (
            id, verifying_key,
            log_ino, log_file_len, log_ctime, log_ctime_nsec,
            anchor_ino, anchor_len, anchor_ctime, anchor_ctime_nsec,
            log_len, log_whole, prefix_blake3,
            head_seq, head_op_id, anchor_seq, anchor_op_id, complete,
            manifest_ino, manifest_len, manifest_ctime, manifest_ctime_nsec,
            base_seq, base_op_id
        ) VALUES (
            1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
            ?18, ?19, ?20, ?21, ?22, ?23
        ) ON CONFLICT(id) DO UPDATE SET
            verifying_key = excluded.verifying_key,
            log_ino = excluded.log_ino,
            log_file_len = excluded.log_file_len,
            log_ctime = excluded.log_ctime,
            log_ctime_nsec = excluded.log_ctime_nsec,
            anchor_ino = excluded.anchor_ino,
            anchor_len = excluded.anchor_len,
            anchor_ctime = excluded.anchor_ctime,
            anchor_ctime_nsec = excluded.anchor_ctime_nsec,
            log_len = excluded.log_len,
            log_whole = excluded.log_whole,
            prefix_blake3 = excluded.prefix_blake3,
            head_seq = excluded.head_seq,
            head_op_id = excluded.head_op_id,
            anchor_seq = excluded.anchor_seq,
            anchor_op_id = excluded.anchor_op_id,
            complete = excluded.complete,
            manifest_ino = excluded.manifest_ino,
            manifest_len = excluded.manifest_len,
            manifest_ctime = excluded.manifest_ctime,
            manifest_ctime_nsec = excluded.manifest_ctime_nsec,
            base_seq = excluded.base_seq,
            base_op_id = excluded.base_op_id",
        params![
            meta.verifying_key,
            log_ino,
            log_file_len,
            log_ctime,
            log_ctime_nsec,
            anchor_ino,
            anchor_len,
            anchor_ctime,
            anchor_ctime_nsec,
            meta.log_len as i64,
            i64::from(meta.log_whole),
            meta.prefix_blake3.as_slice(),
            meta.head_seq as i64,
            meta.head_op_id.map(|id| id.to_string()),
            meta.anchor_seq.map(|s| s as i64),
            meta.anchor_op_id.map(|id| id.to_string()),
            i64::from(meta.complete),
            manifest_ino,
            manifest_len,
            manifest_ctime,
            manifest_ctime_nsec,
            meta.base_seq as i64,
            meta.base_op_id.map(|id| id.to_string()),
        ],
    )?;
    Ok(())
}

const SCHEMA_SQL: &str = "
CREATE TABLE meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    verifying_key TEXT NOT NULL,
    log_ino INTEGER,
    log_file_len INTEGER,
    log_ctime INTEGER,
    log_ctime_nsec INTEGER,
    anchor_ino INTEGER,
    anchor_len INTEGER,
    anchor_ctime INTEGER,
    anchor_ctime_nsec INTEGER,
    log_len INTEGER NOT NULL,
    log_whole INTEGER NOT NULL CHECK (log_whole IN (0, 1)),
    prefix_blake3 BLOB NOT NULL CHECK (length(prefix_blake3) = 32),
    head_seq INTEGER NOT NULL,
    head_op_id TEXT,
    anchor_seq INTEGER,
    anchor_op_id TEXT,
    complete INTEGER NOT NULL CHECK (complete IN (0, 1)),
    manifest_ino INTEGER,
    manifest_len INTEGER,
    manifest_ctime INTEGER,
    manifest_ctime_nsec INTEGER,
    base_seq INTEGER NOT NULL,
    base_op_id TEXT
);

CREATE TABLE ops (
    seq INTEGER PRIMARY KEY,
    op_id TEXT NOT NULL UNIQUE,
    at INTEGER NOT NULL
);

CREATE TABLE changes (
    id TEXT PRIMARY KEY,
    seq_order INTEGER NOT NULL UNIQUE,
    repo TEXT NOT NULL COLLATE NOCASE,
    pr INTEGER NOT NULL,
    author_json TEXT NOT NULL,
    author_session TEXT,
    seen INTEGER NOT NULL,
    status TEXT NOT NULL,
    closed INTEGER NOT NULL CHECK (closed IN (0, 1)),
    current_rev TEXT,
    last_op_id TEXT,
    intent_summary TEXT,
    intent_body TEXT,
    intent_task TEXT,
    landing_json TEXT,
    landing_after TEXT,
    undo_json TEXT,
    reverted_by TEXT,
    undone_by_json TEXT NOT NULL
);
CREATE UNIQUE INDEX changes_repo_pr ON changes (repo COLLATE NOCASE, pr);
CREATE INDEX changes_repo_status_order ON changes (repo COLLATE NOCASE, status, seq_order);
CREATE INDEX changes_session_order ON changes (author_session, seq_order);
CREATE INDEX changes_seen ON changes (seen);
CREATE UNIQUE INDEX changes_repo_trunk ON changes (repo COLLATE NOCASE, landing_after)
    WHERE landing_after IS NOT NULL;

CREATE TABLE revisions (
    change_id TEXT NOT NULL REFERENCES changes(id) ON DELETE CASCADE,
    ord INTEGER NOT NULL,
    id TEXT NOT NULL,
    base TEXT NOT NULL,
    head TEXT NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (change_id, ord)
) WITHOUT ROWID;

CREATE TABLE evidence (
    change_id TEXT NOT NULL REFERENCES changes(id) ON DELETE CASCADE,
    ord INTEGER NOT NULL,
    revision TEXT NOT NULL,
    kind TEXT NOT NULL,
    check_name TEXT NOT NULL,
    result TEXT NOT NULL,
    source TEXT NOT NULL,
    attest_json TEXT,
    at INTEGER NOT NULL,
    PRIMARY KEY (change_id, ord)
) WITHOUT ROWID;
CREATE INDEX evidence_change_rev_ord ON evidence (change_id, revision, ord);

CREATE TABLE classes (
    change_id TEXT NOT NULL REFERENCES changes(id) ON DELETE CASCADE,
    ord INTEGER NOT NULL,
    revision TEXT NOT NULL,
    class TEXT NOT NULL,
    because TEXT,
    docs INTEGER NOT NULL CHECK (docs IN (0, 1)),
    policy TEXT NOT NULL,
    raised_json TEXT NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (change_id, ord)
) WITHOUT ROWID;

CREATE TABLE degradations (
    change_id TEXT NOT NULL REFERENCES changes(id) ON DELETE CASCADE,
    ord INTEGER NOT NULL,
    revision TEXT NOT NULL,
    what_json TEXT NOT NULL,
    why TEXT NOT NULL,
    at INTEGER NOT NULL,
    restored INTEGER,
    PRIMARY KEY (change_id, ord)
) WITHOUT ROWID;

CREATE TABLE trains (
    repo TEXT PRIMARY KEY COLLATE NOCASE,
    data_json TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE candidates (
    id TEXT PRIMARY KEY,
    repo TEXT NOT NULL COLLATE NOCASE,
    seq INTEGER NOT NULL UNIQUE,
    tree TEXT NOT NULL,
    commit_id TEXT NOT NULL,
    sole_change_id TEXT,
    sole_revision TEXT,
    is_red INTEGER NOT NULL CHECK (is_red IN (0, 1)),
    data_json TEXT NOT NULL
);
CREATE INDEX candidates_repo_tree_seq ON candidates (repo COLLATE NOCASE, tree, seq DESC);
CREATE INDEX candidates_red_alone
    ON candidates (repo COLLATE NOCASE, sole_change_id, sole_revision, seq DESC)
    WHERE is_red = 1 AND sole_change_id IS NOT NULL;

CREATE TABLE outside (
    ord INTEGER PRIMARY KEY,
    repo TEXT NOT NULL COLLATE NOCASE,
    before_commit TEXT,
    after_commit TEXT NOT NULL,
    at INTEGER NOT NULL
);
CREATE INDEX outside_repo ON outside (repo COLLATE NOCASE, ord);

CREATE VIRTUAL TABLE intent_fts USING fts5(
    change_id UNINDEXED,
    summary,
    body,
    task,
    tokenize='unicode61'
);
";
