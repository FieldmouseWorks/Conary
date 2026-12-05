//! Fast, lock-free read-only reader over an existing `ledger-index.db`.
//!
//! Used by local diagnostic commands such as `cn flow status` that must answer
//! in a few milliseconds without acquiring locks, mutating files, or rebuilding
//! the index. Missing, incomplete, or mismatched-schema indexes degrade cleanly
//! to `Ok(None)`.

use std::fs;
use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use crate::id::{CandidateId, ChangeId};
use crate::ledger::{Candidate, Change, Train};
use crate::op::Repo;

use super::{DB, IndexError, query, schema};

/// Read-only view of an existing `ledger-index.db` snapshot.
pub struct ReadOnlyLedgerIndex {
    conn: Connection,
}

impl ReadOnlyLedgerIndex {
    /// Opens `<index_dir>/ledger-index.db` in `SQLITE_OPEN_READ_ONLY` mode if
    /// it exists as a regular non-symlink file, matches [`schema::SCHEMA_VERSION`],
    /// and has a complete metadata row. Returns `Ok(None)` when absent or not
    /// ready (never creates or modifies anything on disk).
    pub fn open(index_dir: &Path) -> Result<Option<Self>, IndexError> {
        let db_path = index_dir.join(DB);
        let meta = match fs::symlink_metadata(&db_path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(schema::BUSY_TIMEOUT)?;
        conn.pragma_update(None, "query_only", "ON")?;
        if !schema::has_current_schema(&conn)? {
            return Ok(None);
        }
        let Some(index_meta) = schema::read_meta(&conn)? else {
            return Ok(None);
        };
        if !index_meta.complete {
            return Ok(None);
        }
        Ok(Some(Self { conn }))
    }

    /// Looks up one change by repository and PR number (case-insensitive repo).
    pub fn by_pr(&self, repo: &Repo, pr: u64) -> Result<Option<Change>, IndexError> {
        query::load_change_by_pr(&self.conn, repo, pr)
    }

    /// Looks up one change by id.
    pub fn change(&self, id: ChangeId) -> Result<Option<Change>, IndexError> {
        query::load_change(&self.conn, id)
    }

    /// Looks up a repository's train state.
    pub fn train(&self, repo: &Repo) -> Result<Option<Train>, IndexError> {
        query::load_train(&self.conn, repo)
    }

    /// Looks up one candidate by id.
    pub fn candidate(&self, id: CandidateId) -> Result<Option<Candidate>, IndexError> {
        query::load_candidate(&self.conn, id)
    }

    /// Candidates holding a change out of `repo`'s train as red alone.
    pub fn red_alone(&self, repo: &Repo) -> Result<Vec<CandidateId>, IndexError> {
        query::query_red_alone(&self.conn, repo)
    }
}
