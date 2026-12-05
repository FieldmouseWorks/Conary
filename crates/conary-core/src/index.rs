//! Per-consumer rebuildable SQLite WAL index (`ledger-index.db`) over
//! `ops.jsonl`, with FTS5 intent search.
//!
//! `ops.jsonl` remains the sole cryptographic source of truth.
//! `ledger-index.db` is strictly a private, rebuildable, per-consumer cache
//! kept in a dedicated directory (zero cross-UID WAL `-shm` sharing, tagged
//! with `CACHEDIR.TAG`, never tagging the ledger or data root itself).
//!
//! Any missing, corrupt, incomplete, wrong-key, or wrong-`user_version`
//! database (older or newer alike, for safe rollback) is removed and rebuilt
//! cleanly from `ops.jsonl` via streaming `BufReader` verification.

use std::fs::{self, DirBuilder, File, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use ed25519_dalek::VerifyingKey;
use rusqlite::{Connection, ErrorCode};
use rustix::fs::{Access, Mode, OFlags};
use serde_json::Value;

use crate::id::{CandidateId, ChangeId, RevisionId};
use crate::ledger::{Candidate, CandidateLookup, Change, Evidence, Status, Train};
use crate::log::{self, LogError};
use crate::notes::{Links, Note};
use crate::op::Repo;
use crate::rpc::{self, QuerySource};

mod admin;
mod apply;
mod query;
mod schema;
#[cfg(test)]
mod tests;

pub use admin::{Freshness, IndexCleared, IndexStatus, IndexVerify, clear, status, verify};
pub use query::{SearchFilter, SearchHit};
pub use schema::SCHEMA_VERSION;

/// The index database filename inside its dedicated index directory.
pub const DB: &str = "ledger-index.db";

/// Cross-process advisory lockfile serializing index creation, rebuilds,
/// catch-up writes, and clears inside an index directory.
const LOCK: &str = "ledger-index.lock";

/// Cache directory tag (<https://bford.info/cachedir/>).
pub const TAG: &str = "CACHEDIR.TAG";

const TAGGED: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by conary: rebuildable ledger index\n\
# over ops.jsonl, safe to exclude from backups.\n\
# For information about cache directory tags, see https://bford.info/cachedir/\n";

/// Errors returned while opening, refreshing, or querying [`LedgerIndex`].
#[derive(Debug)]
pub enum IndexError {
    /// Reading or verifying `ops.jsonl` or `anchor` failed.
    Log(LogError),
    /// The log verified, but an op in it doesn't apply.
    Invalid(String),
    /// Filesystem error preparing the index directory.
    Io(io::Error),
    /// SQLite error.
    Sqlite(rusqlite::Error),
    /// Stored row data in the index could not be decoded.
    CorruptIndex(String),
}

impl IndexError {
    /// Whether this error indicates the index directory or SQLite file is
    /// unavailable or unwritable (safe to fall back to streaming
    /// `reader::read` when `--index-dir` was not explicitly given), rather
    /// than a real ledger verification or replay error.
    pub fn is_storage_unavailable(&self) -> bool {
        match self {
            Self::Io(_) => true,
            Self::Sqlite(e) => matches!(
                e.sqlite_error_code(),
                Some(
                    ErrorCode::CannotOpen
                        | ErrorCode::ReadOnly
                        | ErrorCode::PermissionDenied
                        | ErrorCode::DiskFull
                        | ErrorCode::SystemIoFailure
                )
            ),
            Self::Log(_) | Self::Invalid(_) | Self::CorruptIndex(_) => false,
        }
    }
}

impl std::fmt::Display for IndexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Log(e) => e.fmt(f),
            Self::Invalid(e) => f.write_str(e),
            Self::Io(e) => write!(f, "ledger index: {e}"),
            Self::Sqlite(e) => write!(f, "ledger index sqlite: {e}"),
            Self::CorruptIndex(e) => write!(f, "ledger index: {e}"),
        }
    }
}

impl std::error::Error for IndexError {}

impl From<LogError> for IndexError {
    fn from(e: LogError) -> Self {
        Self::Log(e)
    }
}

impl From<io::Error> for IndexError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<rusqlite::Error> for IndexError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

/// Resolves the dedicated index directory for `ledger_dir`:
///
/// 1. Explicit `given` (`--index-dir` / `CONARY_INDEX_DIR`), if set.
/// 2. Systemd `$CACHE_DIRECTORY/ledger-index`, if `CACHE_DIRECTORY` is set.
/// 3. `ledger_dir/index` when `ledger_dir` exists, is owned by the current
///    effective UID, and either `ledger_dir/index` already exists as a
///    non-symlink writable directory owned by the current effective UID or
///    `ledger_dir` itself is writable so `ledger_dir/index` can be created
///    (avoids cross-UID WAL `-shm` sharing while staying self-contained in
///    writable same-UID setups and test directories).
/// 4. Per-user `$XDG_CACHE_HOME/conary/index/<hash>` or
///    `$HOME/.cache/conary/index/<hash>` when reading another UID's or a
///    read-only ledger directory.
pub fn resolve_dir(given: Option<&Path>, ledger_dir: &Path) -> PathBuf {
    if let Some(dir) = given {
        return dir.to_path_buf();
    }
    if let Some(cache_dir) = env_first_path("CACHE_DIRECTORY") {
        return cache_dir.join("ledger-index");
    }
    let euid = rustix::process::geteuid().as_raw();
    if fs::metadata(ledger_dir).is_ok_and(|m| m.uid() == euid) {
        let local = ledger_dir.join("index");
        if can_use_local_index(ledger_dir, &local, euid) {
            return local;
        }
    }
    if let Some(cache_home) = user_cache_home() {
        let canonical = fs::canonicalize(ledger_dir).unwrap_or_else(|_| ledger_dir.to_path_buf());
        let digest = blake3::hash(canonical.as_os_str().as_encoded_bytes());
        let short = &digest.to_hex()[..16];
        return cache_home.join("conary").join("index").join(short);
    }
    ledger_dir.join("index")
}

fn can_use_local_index(ledger_dir: &Path, local: &Path, euid: u32) -> bool {
    let check_dir = match fs::symlink_metadata(local) {
        Ok(meta) => {
            if !is_owned_local_index_dir(
                meta.file_type().is_symlink(),
                meta.is_dir(),
                meta.uid(),
                euid,
            ) {
                return false;
            }
            local
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => ledger_dir,
        Err(_) => return false,
    };
    rustix::fs::access(check_dir, Access::WRITE_OK | Access::EXEC_OK).is_ok()
}

fn is_owned_local_index_dir(is_symlink: bool, is_dir: bool, uid: u32, euid: u32) -> bool {
    !is_symlink && is_dir && uid == euid
}

fn env_first_path(var: &str) -> Option<PathBuf> {
    let raw = std::env::var_os(var)?;
    let s = raw.to_str()?;
    let first = s.split(':').find(|part| !part.is_empty())?;
    Some(PathBuf::from(first))
}

fn user_cache_home() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".cache"))
}

struct Db {
    conn: Connection,
    file: Option<(u64, u64)>,
}

/// Per-consumer rebuildable SQLite WAL index over a ledger directory.
pub struct LedgerIndex {
    ledger_dir: PathBuf,
    index_dir: PathBuf,
    key: VerifyingKey,
    db: Mutex<Db>,
}

impl LedgerIndex {
    /// Opens (or creates) `ledger-index.db` in `index_dir` for the ledger at
    /// `ledger_dir`, verifies and indexes `ops.jsonl` (incrementally if
    /// already present and valid, or via full streaming rebuild otherwise).
    pub fn open(
        ledger_dir: &Path,
        index_dir: &Path,
        key: VerifyingKey,
    ) -> Result<Self, IndexError> {
        let was_writable_by_others = prepare_index_dir(index_dir, ledger_dir)?;
        let _flock = IndexLock::acquire(index_dir)?;
        let db = if was_writable_by_others {
            build_fresh_db_locked(ledger_dir, index_dir, &key)?
        } else {
            open_and_sync_locked(ledger_dir, index_dir, &key)?
        };
        Ok(Self {
            ledger_dir: ledger_dir.to_path_buf(),
            index_dir: index_dir.to_path_buf(),
            key,
            db: Mutex::new(db),
        })
    }

    /// The ledger directory this index mirrors.
    pub fn ledger_dir(&self) -> &Path {
        &self.ledger_dir
    }

    /// The dedicated index directory holding `ledger-index.db`.
    pub fn index_dir(&self) -> &Path {
        &self.index_dir
    }

    /// Path to `ledger-index.db`.
    pub fn path(&self) -> PathBuf {
        self.index_dir.join(DB)
    }

    /// The ledger's verifying key.
    pub fn key(&self) -> VerifyingKey {
        self.key
    }

    /// Brings the index up to date with `ops.jsonl` and `anchor`.
    ///
    /// - Returns immediately with zero bytes read from `ops.jsonl` when the
    ///   file stamps match `meta`.
    /// - Performs O(appended) incremental catch-up after streaming-verifying
    ///   the prefix digest when the log only grew.
    /// - Automatically removes and rebuilds `ledger-index.db` if the DB is
    ///   missing, corrupt, incomplete, or has a different `user_version` or
    ///   `verifying_key`.
    /// - Never masks real `ops.jsonl` corruption or anchor mismatches.
    pub fn refresh(&self) -> Result<(), IndexError> {
        let mut db = self.lock();
        self.refresh_locked(&mut db)
    }

    /// Forces a single-pass removal and streaming rebuild of `ledger-index.db`
    /// in `index_dir` from `ops.jsonl`, skipping any initial open/refresh pass.
    pub fn rebuild_at(
        ledger_dir: &Path,
        index_dir: &Path,
        key: VerifyingKey,
    ) -> Result<IndexStatus, IndexError> {
        prepare_index_dir(index_dir, ledger_dir)?;
        let _flock = IndexLock::acquire(index_dir)?;
        let fresh = build_fresh_db_locked(ledger_dir, index_dir, &key)?;
        drop(fresh);
        Ok(admin::status(index_dir, ledger_dir, &key))
    }

    /// Forces a complete removal and streaming rebuild of `ledger-index.db`
    /// from `ops.jsonl`.
    pub fn rebuild(&self) -> Result<IndexStatus, IndexError> {
        let mut db = self.lock();
        prepare_index_dir(&self.index_dir, &self.ledger_dir)?;
        let _flock = IndexLock::acquire(&self.index_dir)?;
        // Close existing connection by replacing it with a freshly created DB.
        let fresh = build_fresh_db_locked(&self.ledger_dir, &self.index_dir, &self.key)?;
        *db = fresh;
        drop(_flock);
        drop(db);
        Ok(admin::status(&self.index_dir, &self.ledger_dir, &self.key))
    }

    /// Looks up one change by id.
    pub fn change(&self, id: ChangeId) -> Result<Option<Change>, IndexError> {
        self.read(|conn| query::load_change(conn, id))
    }

    /// Looks up one change by repository and PR number (case-insensitive repo).
    pub fn by_pr(&self, repo: &Repo, pr: u64) -> Result<Option<Change>, IndexError> {
        self.read(|conn| query::load_change_by_pr(conn, repo, pr))
    }

    /// Lists change summaries matching optional filters, oldest first, in the
    /// exact JSON shape of [`rpc::summary`].
    pub fn list(
        &self,
        repo: Option<&Repo>,
        session: Option<&str>,
        status: Option<Status>,
        since: Option<i64>,
    ) -> Result<Vec<Value>, IndexError> {
        self.read(|conn| query::list_change_summaries(conn, repo, session, status, since))
    }

    /// Lists full [`Change`] records for optional `repo`, oldest first.
    pub fn changes_in(&self, repo: Option<&Repo>) -> Result<Vec<Change>, IndexError> {
        self.read(|conn| {
            let mut out = Vec::new();
            let ids: Vec<String> = if let Some(r) = repo {
                let mut stmt = conn.prepare_cached(
                    "SELECT id FROM changes WHERE repo = ?1 COLLATE NOCASE ORDER BY seq_order ASC",
                )?;
                stmt.query_map([r.to_string()], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            } else {
                let mut stmt =
                    conn.prepare_cached("SELECT id FROM changes ORDER BY seq_order ASC")?;
                stmt.query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            for id_s in ids {
                let id: ChangeId = id_s
                    .parse()
                    .map_err(|e| IndexError::CorruptIndex(format!("invalid change id: {e}")))?;
                if let Some(c) = query::load_change(conn, id)? {
                    out.push(c);
                }
            }
            Ok(out)
        })
    }

    /// Queries evidence for `change`, optionally narrowed to `revision`.
    pub fn evidence(
        &self,
        change: ChangeId,
        revision: Option<RevisionId>,
    ) -> Result<Option<Vec<Evidence>>, IndexError> {
        self.read(|conn| query::query_evidence(conn, change, revision))
    }

    /// Notes of every landed change in `repo`, oldest first.
    pub fn landings(&self, repo: &Repo, links: Links) -> Result<Vec<Note>, IndexError> {
        self.read(|conn| query::query_landings(conn, repo, links))
    }

    /// Candidate commits in `repo` whose tree matches `tree`, newest first.
    pub fn candidate_commits_for_tree(
        &self,
        repo: &Repo,
        tree: &str,
    ) -> Result<Vec<String>, IndexError> {
        self.read(|conn| query::candidate_commits_for_tree(conn, repo, tree))
    }

    /// Full-text search over change intents (`summary`, `body`, `task`).
    pub fn search(
        &self,
        query_text: &str,
        filter: &SearchFilter,
    ) -> Result<Vec<SearchHit>, IndexError> {
        self.read(|conn| query::search_intents(conn, query_text, filter))
    }

    /// Looks up a repo's train state.
    pub fn train(&self, repo: &Repo) -> Result<Option<Train>, IndexError> {
        self.read(|conn| query::load_train(conn, repo))
    }

    /// Looks up one candidate by id.
    pub fn candidate(&self, id: CandidateId) -> Result<Option<Candidate>, IndexError> {
        self.read(|conn| query::load_candidate(conn, id))
    }

    /// Candidates holding a change out of `repo`'s train as red alone.
    pub fn red_alone(&self, repo: &Repo) -> Result<Vec<CandidateId>, IndexError> {
        self.read(|conn| query::query_red_alone(conn, repo))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Db> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read<T>(&self, f: impl Fn(&Connection) -> Result<T, IndexError>) -> Result<T, IndexError> {
        let mut db = self.lock();
        match f(&db.conn) {
            Err(IndexError::Sqlite(e)) if is_db_damaged(&e) => {
                self.recover_and_sync(&mut db)?;
                f(&db.conn)
            }
            Err(IndexError::CorruptIndex(_)) => {
                self.recover_and_sync(&mut db)?;
                f(&db.conn)
            }
            other => other,
        }
    }

    fn refresh_locked(&self, db: &mut Db) -> Result<(), IndexError> {
        let db_path = self.path();
        let key_hex = schema::verifying_key_hex(&self.key);
        // Lock-free fast path when our open handle is already on the current
        // private inode, has healthy metadata, and matches ops.jsonl's stamp.
        if db.file == file_identity(&db_path)
            && db_files_are_private(&db_path).unwrap_or(false)
            && let Ok(Some(meta)) = check_healthy_meta(&db.conn, &key_hex)
            && schema::stamp(&self.ledger_dir) == meta.stamp
        {
            return Ok(());
        }

        let was_writable_by_others = prepare_index_dir(&self.index_dir, &self.ledger_dir)?;
        let _flock = IndexLock::acquire(&self.index_dir)?;
        if was_writable_by_others || !db_files_are_private(&db_path)? {
            *db = build_fresh_db_locked(&self.ledger_dir, &self.index_dir, &self.key)?;
            return Ok(());
        }
        if db.file != file_identity(&db_path) {
            *db = open_and_sync_locked(&self.ledger_dir, &self.index_dir, &self.key)?;
            return Ok(());
        }
        sync_existing_locked(&self.ledger_dir, &self.index_dir, &self.key, db)
    }

    fn recover_and_sync(&self, db: &mut Db) -> Result<(), IndexError> {
        let was_writable_by_others = prepare_index_dir(&self.index_dir, &self.ledger_dir)?;
        let _flock = IndexLock::acquire(&self.index_dir)?;
        let db_path = self.path();
        if !was_writable_by_others
            && db.file != file_identity(&db_path)
            && db_files_are_private(&db_path)?
        {
            *db = open_and_sync_locked(&self.ledger_dir, &self.index_dir, &self.key)?;
            return Ok(());
        }
        *db = build_fresh_db_locked(&self.ledger_dir, &self.index_dir, &self.key)?;
        Ok(())
    }
}

impl CandidateLookup for LedgerIndex {
    fn candidate_commits_for_tree(&self, repo: &Repo, tree: &str) -> Result<Vec<String>, String> {
        LedgerIndex::candidate_commits_for_tree(self, repo, tree).map_err(|e| e.to_string())
    }
}

impl QuerySource for LedgerIndex {
    fn get_change(&self, id: ChangeId) -> Result<Option<Change>, rpc::Error> {
        self.change(id)
            .map_err(|e| rpc::Error::new(rpc::Error::FAILED, e.to_string()))
    }

    fn get_by_pr(&self, repo: &Repo, pr: u64) -> Result<Option<Change>, rpc::Error> {
        self.by_pr(repo, pr)
            .map_err(|e| rpc::Error::new(rpc::Error::FAILED, e.to_string()))
    }

    fn list_changes(
        &self,
        repo: Option<&Repo>,
        session: Option<&str>,
        status: Option<Status>,
        since: Option<i64>,
    ) -> Result<Vec<Value>, rpc::Error> {
        self.list(repo, session, status, since)
            .map_err(|e| rpc::Error::new(rpc::Error::FAILED, e.to_string()))
    }

    fn get_evidence(
        &self,
        change: ChangeId,
        revision: Option<RevisionId>,
    ) -> Result<Option<Vec<Evidence>>, rpc::Error> {
        self.evidence(change, revision)
            .map_err(|e| rpc::Error::new(rpc::Error::FAILED, e.to_string()))
    }

    fn get_landings(&self, repo: &Repo) -> Result<Vec<Note>, rpc::Error> {
        self.landings(repo, Links::Kept)
            .map_err(|e| rpc::Error::new(rpc::Error::FAILED, e.to_string()))
    }
}

fn check_healthy_meta(conn: &Connection, key_hex: &str) -> rusqlite::Result<Option<schema::Meta>> {
    if !schema::has_current_schema(conn)? {
        return Ok(None);
    }
    let Some(meta) = schema::read_meta(conn)? else {
        return Ok(None);
    };
    if !meta.complete || meta.verifying_key != key_hex {
        return Ok(None);
    }
    Ok(Some(meta))
}

/// Cross-process advisory exclusive lock on `<index_dir>/ledger-index.lock`.
///
/// Serializes first-time DB creation, recreation, rebuilds, incremental
/// catch-up mutations, and `clear()`. Each acquisition opens a fresh file
/// description so Linux `flock(2)` serializes both sibling threads in the same
/// process and independent processes.
pub(crate) struct IndexLock {
    file: File,
}

impl IndexLock {
    pub(crate) fn acquire(index_dir: &Path) -> io::Result<Self> {
        let lock_path = index_dir.join(LOCK);
        let fd = rustix::fs::open(
            &lock_path,
            OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io::Error::from)?;
        let file = File::from(fd);
        let meta = file.metadata()?;
        let euid = rustix::process::geteuid().as_raw();
        if !meta.file_type().is_file() || meta.uid() != euid || meta.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "index lockfile {} must be a private regular file owned by current user",
                    lock_path.display()
                ),
            ));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            file.set_permissions(Permissions::from_mode(0o600))?;
        }
        file.lock()?;
        Ok(Self { file })
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn check_index_dir_metadata(
    index_dir: &Path,
    is_symlink: bool,
    is_dir: bool,
    uid: u32,
    mode: u32,
    euid: u32,
    is_ledger_root: bool,
) -> io::Result<bool> {
    if is_symlink {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "index directory {} must not be a symlink",
                index_dir.display()
            ),
        ));
    }
    if !is_dir {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("index path {} is not a directory", index_dir.display()),
        ));
    }
    if uid != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "index directory {} is owned by uid {uid}, not current uid {euid}",
                index_dir.display()
            ),
        ));
    }
    Ok(!is_ledger_root && (mode & 0o777 != 0o700))
}

/// Prepares `index_dir` as a private `0700` directory owned by the current
/// effective UID (rejecting symlinks, non-directories, and foreign owners).
/// Returns `Ok(true)` if an existing dedicated index directory had group/world
/// write bits set (`mode & 0o022 != 0`) prior to tightening so callers do not
/// trust pre-existing DB files inside it without rebuilding from `ops.jsonl`.
fn prepare_index_dir(index_dir: &Path, ledger_dir: &Path) -> io::Result<bool> {
    // Reject an existing symlink or non-directory before DirBuilder::create
    // follows symlinks to an existing target directory.
    match fs::symlink_metadata(index_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "index directory {} must not be a symlink",
                        index_dir.display()
                    ),
                ));
            }
            if !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("index path {} is not a directory", index_dir.display()),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(index_dir)?;

    let meta = fs::symlink_metadata(index_dir)?;
    let euid = rustix::process::geteuid().as_raw();
    let is_ledger_root = same_dir(index_dir, ledger_dir);
    let old_mode = meta.permissions().mode();
    let was_writable_by_others = !is_ledger_root && (old_mode & 0o022 != 0);
    let needs_chmod = check_index_dir_metadata(
        index_dir,
        meta.file_type().is_symlink(),
        meta.is_dir(),
        meta.uid(),
        old_mode,
        euid,
        is_ledger_root,
    )?;
    if needs_chmod {
        fs::set_permissions(index_dir, Permissions::from_mode(0o700))?;
    }
    // Never write CACHEDIR.TAG into the ledger root itself.
    if !is_ledger_root
        && !log::log_path(index_dir).exists()
        && !log::anchor_path(index_dir).exists()
        && !log::key_path(index_dir).exists()
    {
        write_cachedir_tag(index_dir)?;
    }
    Ok(was_writable_by_others)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (dir_identity(a), dir_identity(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

fn dir_identity(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

fn write_cachedir_tag(dir: &Path) -> io::Result<()> {
    let path = dir.join(TAG);
    let euid = rustix::process::geteuid().as_raw();
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if is_private_regular_file(
                meta.file_type().is_symlink(),
                meta.file_type().is_file(),
                meta.uid(),
                meta.nlink(),
                meta.permissions().mode(),
                euid,
            ) {
                return Ok(());
            }
            // Unlink any preplanted symlink, hardlink, foreign-owned, or
            // group/world-accessible tag file before recreating it privately.
            fs::remove_file(&path)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut tmp = tempfile::Builder::new().prefix(".tag").tempfile_in(dir)?;
    tmp.as_file()
        .set_permissions(Permissions::from_mode(0o600))?;
    tmp.write_all(TAGGED.as_bytes())?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(&path) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.error),
    }
}

const DB_SUFFIXES: [&str; 4] = ["", "-wal", "-shm", "-journal"];

fn db_file_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut name = db_path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn is_private_regular_file(
    is_symlink: bool,
    is_file: bool,
    uid: u32,
    nlink: u64,
    mode: u32,
    euid: u32,
) -> bool {
    !is_symlink && is_file && uid == euid && nlink == 1 && (mode & 0o077 == 0)
}

/// Validates `ledger-index.db` and any existing SQLite sidecars (`-wal`,
/// `-shm`, `-journal`) without following symlinks. Returns `Ok(true)` only
/// when `ledger-index.db` exists and every present file is a non-symlink
/// regular file owned by the current effective UID with `nlink == 1` and
/// `mode & 0o077 == 0`.
pub(crate) fn db_files_are_private(db_path: &Path) -> io::Result<bool> {
    let euid = rustix::process::geteuid().as_raw();
    for (idx, suffix) in DB_SUFFIXES.iter().enumerate() {
        let p = db_file_path(db_path, suffix);
        match fs::symlink_metadata(&p) {
            Ok(meta) => {
                if !is_private_regular_file(
                    meta.file_type().is_symlink(),
                    meta.file_type().is_file(),
                    meta.uid(),
                    meta.nlink(),
                    meta.permissions().mode(),
                    euid,
                ) {
                    return Ok(false);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if idx == 0 {
                    return Ok(false);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn tighten_db_files_0600(db_path: &Path) -> io::Result<()> {
    for suffix in DB_SUFFIXES {
        let p = db_file_path(db_path, suffix);
        match fs::symlink_metadata(&p) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_file() => {
                if meta.permissions().mode() & 0o777 != 0o600 {
                    fs::set_permissions(&p, Permissions::from_mode(0o600))?;
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn file_identity(path: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(path)
        .ok()
        .filter(|m| !m.file_type().is_symlink() && m.file_type().is_file())
        .map(|m| (m.dev(), m.ino()))
}

/// Removes `path` and its SQLite sidecars (`-wal`, `-shm`, `-journal`).
/// Returns `Ok(true)` if at least one file was removed, `Ok(false)` if none
/// existed, or the first non-`NotFound` I/O error encountered.
pub(crate) fn remove_db_files(path: &Path) -> io::Result<bool> {
    let mut removed = false;
    for suffix in DB_SUFFIXES {
        match fs::remove_file(db_file_path(path, suffix)) {
            Ok(()) => removed = true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(removed)
}

fn is_db_damaged(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(
            ErrorCode::DatabaseCorrupt
                | ErrorCode::NotADatabase
                | ErrorCode::SchemaChanged
                | ErrorCode::Unknown
        )
    )
}

/// Opens `ledger-index.db` under `IndexLock` and brings it up to date with
/// `ops.jsonl`, reusing an already-fresh DB built by a concurrent opener.
fn open_and_sync_locked(
    ledger_dir: &Path,
    index_dir: &Path,
    key: &VerifyingKey,
) -> Result<Db, IndexError> {
    let db_path = index_dir.join(DB);
    if !db_files_are_private(&db_path)? {
        return build_fresh_db_locked(ledger_dir, index_dir, key);
    }
    match open_existing(&db_path) {
        Ok(mut db) => {
            sync_existing_locked(ledger_dir, index_dir, key, &mut db)?;
            Ok(db)
        }
        Err(e) if is_db_damaged(&e) => build_fresh_db_locked(ledger_dir, index_dir, key),
        Err(e) => Err(e.into()),
    }
}

/// Syncs an open DB handle under `IndexLock`, checking freshness first so
/// concurrent waiters reuse work already completed by an earlier holder.
fn sync_existing_locked(
    ledger_dir: &Path,
    index_dir: &Path,
    key: &VerifyingKey,
    db: &mut Db,
) -> Result<(), IndexError> {
    let key_hex = schema::verifying_key_hex(key);
    let healthy_meta = match check_healthy_meta(&db.conn, &key_hex) {
        Ok(meta) => meta,
        Err(e) if is_db_damaged(&e) => {
            *db = build_fresh_db_locked(ledger_dir, index_dir, key)?;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };

    let Some(meta) = healthy_meta else {
        *db = build_fresh_db_locked(ledger_dir, index_dir, key)?;
        return Ok(());
    };

    // Take stamp before reading ops.jsonl or anchor (matches Reader::refresh).
    let now_stamp = schema::stamp(ledger_dir);
    if now_stamp == meta.stamp {
        return Ok(());
    }

    match apply::try_incremental(&mut db.conn, ledger_dir, key, now_stamp, &meta) {
        Ok(apply::Incremental::Applied) => {
            tighten_db_files_0600(&index_dir.join(DB))?;
            Ok(())
        }
        Ok(apply::Incremental::NeedsRebuild) => {
            match apply::rebuild_full(&mut db.conn, ledger_dir, key, now_stamp) {
                Ok(()) => {
                    tighten_db_files_0600(&index_dir.join(DB))?;
                    Ok(())
                }
                Err(IndexError::Sqlite(e)) if is_db_damaged(&e) => {
                    *db = build_fresh_db_locked(ledger_dir, index_dir, key)?;
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
        Err(IndexError::Sqlite(e)) if is_db_damaged(&e) => {
            *db = build_fresh_db_locked(ledger_dir, index_dir, key)?;
            Ok(())
        }
        Err(IndexError::CorruptIndex(_)) => {
            *db = build_fresh_db_locked(ledger_dir, index_dir, key)?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn build_fresh_db_locked(
    ledger_dir: &Path,
    index_dir: &Path,
    key: &VerifyingKey,
) -> Result<Db, IndexError> {
    let db_path = index_dir.join(DB);
    let now_stamp = schema::stamp(ledger_dir);
    remove_db_files(&db_path)?;
    let mut fresh = create_fresh_db(&db_path)?;
    apply::rebuild_full(&mut fresh.conn, ledger_dir, key, now_stamp)?;
    tighten_db_files_0600(&db_path)?;
    Ok(fresh)
}

fn open_existing(path: &Path) -> rusqlite::Result<Db> {
    let conn = Connection::open(path)?;
    schema::apply_pragmas(&conn)?;
    Ok(Db {
        conn,
        file: file_identity(path),
    })
}

fn create_fresh_db(path: &Path) -> Result<Db, IndexError> {
    // Atomically create a private 0600 regular file without following symlinks
    // before SQLite opens it (SQLite also inherits 0600 for WAL/SHM sidecars).
    let fd = rustix::fs::open(
        path,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(io::Error::from)?;
    drop(File::from(fd));
    let conn = Connection::open(path)?;
    schema::apply_pragmas(&conn)?;
    schema::create_schema(&conn)?;
    tighten_db_files_0600(path)?;
    Ok(Db {
        conn,
        file: file_identity(path),
    })
}
