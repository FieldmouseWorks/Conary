//! Admin and repair operations on `ledger-index.db`: status, verify, and clear.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use ed25519_dalek::VerifyingKey;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

use crate::log::stream::hash_first;
use crate::log::{self, Anchor};

use super::apply::check_anchor_in_db;
use super::schema::{
    BUSY_TIMEOUT, Meta, SCHEMA_VERSION, has_current_schema, read_meta, stamp, verifying_key_hex,
};
use super::{DB, IndexError, IndexLock, db_files_are_private, remove_db_files};

/// Freshness state of `ledger-index.db` relative to `ops.jsonl` and `anchor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    Fresh,
    Stale,
    Missing,
    Corrupt,
}

/// Snapshot of `ledger-index.db` state reported by `cn index status` and
/// `cn index rebuild`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IndexStatus {
    pub path: PathBuf,
    pub user_version: Option<i64>,
    pub head_seq: Option<u64>,
    pub head_op_id: Option<String>,
    pub byte_offset: Option<u64>,
    pub changes: Option<u64>,
    pub ops: Option<u64>,
    pub candidates: Option<u64>,
    pub db_bytes: u64,
    pub wal_bytes: u64,
    pub freshness: Freshness,
}

/// Result of `cn index verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IndexVerify {
    pub path: PathBuf,
    pub ok: bool,
    pub integrity_check: String,
    pub schema_ok: bool,
    pub prefix_ok: bool,
    pub head_ok: bool,
    pub anchor_ok: bool,
    pub freshness: Freshness,
    pub details: Vec<String>,
}

/// Result of `cn index clear`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IndexCleared {
    pub path: PathBuf,
    pub removed: bool,
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |m| m.len())
}

fn wal_path(db_path: &Path) -> PathBuf {
    let mut name = db_path.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

/// Inspects `ledger-index.db` in `index_dir` without creating or modifying it.
pub fn status(index_dir: &Path, ledger_dir: &Path, key: &VerifyingKey) -> IndexStatus {
    let path = index_dir.join(DB);
    let db_bytes = file_size(&path);
    let wal_bytes = file_size(&wal_path(&path));
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return IndexStatus {
                path,
                user_version: None,
                head_seq: None,
                head_op_id: None,
                byte_offset: None,
                changes: None,
                ops: None,
                candidates: None,
                db_bytes: 0,
                wal_bytes,
                freshness: Freshness::Missing,
            };
        }
        Ok(_) if db_files_are_private(&path).unwrap_or(false) => {}
        _ => {
            return IndexStatus {
                path,
                user_version: None,
                head_seq: None,
                head_op_id: None,
                byte_offset: None,
                changes: None,
                ops: None,
                candidates: None,
                db_bytes,
                wal_bytes,
                freshness: Freshness::Corrupt,
            };
        }
    }

    let opened = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY);
    let conn = match opened {
        Ok(c) => c,
        Err(_) => {
            return IndexStatus {
                path,
                user_version: None,
                head_seq: None,
                head_op_id: None,
                byte_offset: None,
                changes: None,
                ops: None,
                candidates: None,
                db_bytes,
                wal_bytes,
                freshness: Freshness::Corrupt,
            };
        }
    };
    let _ = conn.busy_timeout(BUSY_TIMEOUT);
    let user_version = conn
        .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
        .ok();
    let schema_ok = has_current_schema(&conn).unwrap_or(false);
    let meta = if schema_ok {
        read_meta(&conn).ok().flatten()
    } else {
        None
    };

    let Some(meta) = meta else {
        return IndexStatus {
            path,
            user_version,
            head_seq: None,
            head_op_id: None,
            byte_offset: None,
            changes: None,
            ops: None,
            candidates: None,
            db_bytes,
            wal_bytes,
            freshness: Freshness::Corrupt,
        };
    };

    let count_table = |table: &str| -> Option<u64> {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| {
            r.get::<_, i64>(0)
        })
        .ok()
        .and_then(|n| u64::try_from(n).ok())
    };
    let changes = count_table("changes");
    let ops = count_table("ops");
    let candidates = count_table("candidates");

    let key_matches = meta.verifying_key == verifying_key_hex(key);
    let counts_ok = changes.is_some() && ops.is_some() && candidates.is_some();
    let freshness = if !meta.complete || !key_matches || !counts_ok {
        Freshness::Corrupt
    } else if meta.stamp == stamp(ledger_dir) {
        Freshness::Fresh
    } else {
        Freshness::Stale
    };

    IndexStatus {
        path,
        user_version,
        head_seq: Some(meta.head_seq),
        head_op_id: meta.head_op_id.map(|id| id.to_string()),
        byte_offset: Some(meta.log_len),
        changes,
        ops,
        candidates,
        db_bytes,
        wal_bytes,
        freshness,
    }
}

/// Runs `PRAGMA integrity_check` and verifies `prefix_blake3`, `head_seq`,
/// `head_op_id`, and `anchor` against the log without mutating the index:
/// `ops` holds only the ops after the base, and an anchor at or below the
/// base is checked against the sealed segments.
pub fn verify(index_dir: &Path, ledger_dir: &Path, key: &VerifyingKey) -> IndexVerify {
    let path = index_dir.join(DB);
    let mut details = Vec::new();
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            details.push("ledger-index.db does not exist".into());
            return IndexVerify {
                path,
                ok: false,
                integrity_check: "missing".into(),
                schema_ok: false,
                prefix_ok: false,
                head_ok: false,
                anchor_ok: false,
                freshness: Freshness::Missing,
                details,
            };
        }
        Ok(_) if db_files_are_private(&path).unwrap_or(false) => {}
        _ => {
            details.push(
                "ledger-index.db or sidecar failed private-file validation (symlink, hardlink, foreign owner, or loose mode)"
                    .into(),
            );
            return IndexVerify {
                path,
                ok: false,
                integrity_check: "untrusted".into(),
                schema_ok: false,
                prefix_ok: false,
                head_ok: false,
                anchor_ok: false,
                freshness: Freshness::Corrupt,
                details,
            };
        }
    }

    let conn = match Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(c) => c,
        Err(e) => {
            details.push(format!("failed to open index: {e}"));
            return IndexVerify {
                path,
                ok: false,
                integrity_check: format!("error: {e}"),
                schema_ok: false,
                prefix_ok: false,
                head_ok: false,
                anchor_ok: false,
                freshness: Freshness::Corrupt,
                details,
            };
        }
    };
    let _ = conn.busy_timeout(BUSY_TIMEOUT);

    let integrity_check =
        match conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0)) {
            Ok(s) => s,
            Err(e) => {
                details.push(format!("PRAGMA integrity_check failed: {e}"));
                format!("error: {e}")
            }
        };
    let integrity_ok = integrity_check == "ok";
    if !integrity_ok {
        details.push(format!("integrity_check returned: {integrity_check}"));
    }

    let schema_ok = match has_current_schema(&conn) {
        Ok(true) => true,
        Ok(false) => {
            details.push(format!(
                "schema version or tables do not match expected version {SCHEMA_VERSION}"
            ));
            false
        }
        Err(e) => {
            details.push(format!("schema check failed: {e}"));
            false
        }
    };

    let meta = if schema_ok {
        match read_meta(&conn) {
            Ok(Some(m)) => Some(m),
            Ok(None) => {
                details.push("meta row missing or malformed".into());
                None
            }
            Err(e) => {
                details.push(format!("reading meta failed: {e}"));
                None
            }
        }
    } else {
        None
    };

    let Some(meta) = meta else {
        return IndexVerify {
            path,
            ok: false,
            integrity_check,
            schema_ok,
            prefix_ok: false,
            head_ok: false,
            anchor_ok: false,
            freshness: Freshness::Corrupt,
            details,
        };
    };

    let mut key_ok = true;
    if !meta.complete {
        key_ok = false;
        details.push("index meta.complete is 0".into());
    }
    if meta.verifying_key != verifying_key_hex(key) {
        key_ok = false;
        details.push("index verifying_key does not match ledger public key".into());
    }

    // Verify prefix_blake3 against ops.jsonl bytes 0..meta.log_len.
    let prefix_ok = verify_prefix(ledger_dir, meta.log_len, &meta.prefix_blake3, &mut details);

    // Verify head_seq and head_op_id against the ops table after the base.
    let head_ok = verify_head(&conn, &meta, &mut details);

    // Verify the current anchor: after the base against the ops table, at
    // or below it against the sealed segments.
    let base = meta.base_op_id.map(|op| Anchor {
        seq: meta.base_seq as usize,
        op,
    });
    let anchor_ok = match log::load_anchor(ledger_dir) {
        Ok(anchor) => match check_anchor_in_db(&conn, ledger_dir, key, base, None, anchor) {
            Ok(()) => true,
            Err(e) => {
                details.push(format!("anchor check failed: {e}"));
                false
            }
        },
        Err(e) => {
            details.push(format!("loading anchor failed: {e}"));
            false
        }
    };

    let freshness = if !key_ok || !integrity_ok || !schema_ok {
        Freshness::Corrupt
    } else if meta.stamp == stamp(ledger_dir) {
        Freshness::Fresh
    } else {
        Freshness::Stale
    };

    let ok = integrity_ok && schema_ok && key_ok && prefix_ok && head_ok && anchor_ok;
    IndexVerify {
        path,
        ok,
        integrity_check,
        schema_ok,
        prefix_ok,
        head_ok,
        anchor_ok,
        freshness,
        details,
    }
}

fn verify_prefix(
    ledger_dir: &Path,
    log_len: u64,
    expected: &[u8; 32],
    details: &mut Vec<String>,
) -> bool {
    let log_path = log::log_path(ledger_dir);
    let mut file = match File::open(&log_path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let empty_ok = log_len == 0 && expected == blake3::hash(b"").as_bytes();
            if !empty_ok {
                details.push("ops.jsonl is missing but index has non-empty prefix".into());
            }
            return empty_ok;
        }
        Err(e) => {
            details.push(format!("failed to open ops.jsonl: {e}"));
            return false;
        }
    };
    match hash_first(&mut file, log_len) {
        Ok(Some(got)) if got.as_bytes() == expected => true,
        Ok(Some(_)) => {
            details.push(format!(
                "prefix_blake3 over 0..{log_len} does not match ops.jsonl"
            ));
            false
        }
        Ok(None) => {
            details.push(format!(
                "ops.jsonl is shorter than indexed byte_offset {log_len}"
            ));
            false
        }
        Err(e) => {
            details.push(format!("failed hashing ops.jsonl: {e}"));
            false
        }
    }
}

/// The `ops` table holds exactly the ops after the base, `base_seq + 1 ..=
/// head_seq`, the last of them the head; with none after the base, the
/// head is the base.
fn verify_head(conn: &Connection, meta: &Meta, details: &mut Vec<String>) -> bool {
    let (head_seq, base_seq) = (meta.head_seq, meta.base_seq);
    let Some(after_base) = head_seq.checked_sub(base_seq) else {
        details.push(format!(
            "meta.head_seq ({head_seq}) is below meta.base_seq ({base_seq})"
        ));
        return false;
    };
    // `seq` is the primary key, so a count of `after_base` with the least
    // at `base_seq + 1` and the greatest at `head_seq` is exactly that window.
    let row: rusqlite::Result<(i64, Option<i64>, Option<i64>)> =
        conn.query_row("SELECT count(*), min(seq), max(seq) FROM ops", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        });
    let (count, min_seq, max_seq) = match row {
        Ok(v) => v,
        Err(e) => {
            details.push(format!("querying ops table failed: {e}"));
            return false;
        }
    };
    let min_seq = min_seq.and_then(|s| u64::try_from(s).ok());
    let max_seq = max_seq.and_then(|s| u64::try_from(s).ok());
    let expected = (after_base > 0).then_some((base_seq + 1, head_seq));
    if u64::try_from(count).ok() != Some(after_base) || min_seq.zip(max_seq) != expected {
        details.push(format!(
            "ops count ({count}) / seqs ({min_seq:?}..={max_seq:?}) disagree with meta.base_seq ({base_seq}) + 1 ..= meta.head_seq ({head_seq})"
        ));
        return false;
    }
    let head_op_id = meta.head_op_id;
    if after_base == 0 {
        if head_op_id != meta.base_op_id {
            details
                .push("meta.head_op_id is not meta.base_op_id with no ops after the base".into());
            return false;
        }
        return true;
    }
    let op_id: Option<String> = match conn
        .query_row(
            "SELECT op_id FROM ops WHERE seq = ?1",
            [head_seq as i64],
            |r| r.get(0),
        )
        .optional()
    {
        Ok(v) => v,
        Err(e) => {
            details.push(format!("querying head op_id failed: {e}"));
            return false;
        }
    };
    match (op_id, head_op_id) {
        (Some(got), Some(expected)) if got == expected.to_string() => true,
        _ => {
            details.push("meta.head_op_id does not match ops table at head_seq".into());
            false
        }
    }
}

/// Removes `ledger-index.db` and its WAL/SHM/journal sidecars from `index_dir`.
///
/// Serializes against concurrent `open()` / `refresh()` / `rebuild()` via
/// `ledger-index.lock`, leaving the lockfile itself in place so sibling callers
/// always synchronize on the same inode.
pub fn clear(index_dir: &Path) -> Result<IndexCleared, IndexError> {
    let path = index_dir.join(DB);
    if !index_dir.exists() {
        return Ok(IndexCleared {
            path,
            removed: false,
        });
    }
    let _flock = IndexLock::acquire(index_dir)?;
    let removed = remove_db_files(&path)?;
    Ok(IndexCleared { path, removed })
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn clear_propagates_permission_error_on_read_only_index_dir() {
        let dir = tempfile::tempdir().unwrap();
        let index_dir = dir.path().join("index");
        fs::create_dir_all(&index_dir).unwrap();
        let db = index_dir.join(DB);
        fs::write(&db, b"sqlite-placeholder").unwrap();

        fs::set_permissions(&index_dir, Permissions::from_mode(0o500)).unwrap();
        let res = clear(&index_dir);
        fs::set_permissions(&index_dir, Permissions::from_mode(0o755)).unwrap();

        assert!(
            matches!(res, Err(IndexError::Io(ref e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
            "expected PermissionDenied error from clear on read-only dir, got {res:?}"
        );
        assert!(db.is_file(), "stale DB file should still be present");

        // Once writable again, clear removes it and reports removed=true, then false.
        let cleared = clear(&index_dir).unwrap();
        assert!(cleared.removed);
        assert!(!db.exists());
        let again = clear(&index_dir).unwrap();
        assert!(!again.removed);
    }
}
