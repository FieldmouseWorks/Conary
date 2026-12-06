//! Fast, lock-free read-only reader over an existing `ledger-index.db`.
//!
//! Used by local diagnostic commands such as `cn flow status` that must answer
//! in a few milliseconds without acquiring locks, mutating files, or rebuilding
//! the index. An index that is missing, not ready (incomplete, or a schema not
//! this build's) or fails to open says which, as [`Unopened`], so a caller can
//! degrade cleanly and still say why.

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

/// Why [`ReadOnlyLedgerIndex::open`] has no index to read.
#[derive(Debug)]
pub enum Unopened {
    /// No `ledger-index.db` in the index directory.
    Absent,
    /// One not ready to read: not a regular file (a symlink, say), a schema
    /// other than [`schema::SCHEMA_VERSION`], or a build not complete.
    NotReady,
    /// One that failed to open or read: an I/O or SQLite error.
    Failed(IndexError),
}

impl From<std::io::Error> for Unopened {
    fn from(e: std::io::Error) -> Self {
        Self::Failed(e.into())
    }
}

impl From<rusqlite::Error> for Unopened {
    fn from(e: rusqlite::Error) -> Self {
        Self::Failed(e.into())
    }
}

impl ReadOnlyLedgerIndex {
    /// Opens `<index_dir>/ledger-index.db` in `SQLITE_OPEN_READ_ONLY` mode if
    /// it exists as a regular non-symlink file, matches [`schema::SCHEMA_VERSION`],
    /// and has a complete metadata row; otherwise says why not (never creates
    /// or modifies anything on disk).
    pub fn open(index_dir: &Path) -> Result<Self, Unopened> {
        let db_path = index_dir.join(DB);
        let meta = match fs::symlink_metadata(&db_path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Unopened::Absent),
            Err(e) => return Err(e.into()),
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(Unopened::NotReady);
        }
        let conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(schema::BUSY_TIMEOUT)?;
        conn.pragma_update(None, "query_only", "ON")?;
        if !schema::has_current_schema(&conn)? {
            return Err(Unopened::NotReady);
        }
        match schema::read_meta(&conn)? {
            Some(index_meta) if index_meta.complete => Ok(Self { conn }),
            _ => Err(Unopened::NotReady),
        }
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

#[cfg(test)]
mod tests;
