//! Mutable flow state is private local data, never ledger history.
use super::*;
use crate::events::store::{self, Open};
use rusqlite::{Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

pub(super) mod grant;
pub(super) mod judge_issuance;
pub(super) mod proof_plan;
pub(super) mod step;

pub use grant::Grant;

#[cfg(test)]
mod tests;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

pub(crate) mod pairs {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;
    pub fn serialize<K: Serialize, V: Serialize, S: Serializer>(
        map: &BTreeMap<K, V>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        map.iter().collect::<Vec<_>>().serialize(serializer)
    }
    pub fn deserialize<
        'de,
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    >(
        deserializer: D,
    ) -> Result<BTreeMap<K, V>, D::Error> {
        Ok(Vec::<(K, V)>::deserialize(deserializer)?
            .into_iter()
            .collect())
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Record {
    #[serde(default)]
    pub live: std::collections::BTreeSet<Grant>,
    #[serde(default)]
    pub cleanup: std::collections::BTreeSet<Grant>,
    #[serde(default)]
    pub landing: Option<Landing>,
    #[serde(default)]
    pub pending: Vec<Landing>,
    pub memory: Memory,
    pub decision: Option<Next>,
    pub jobs: Vec<super::jobs::Work>,
    pub failed: Option<Failure>,
    /// What the failed effect said: the status of its retry shows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_why: Option<String>,
    pub succeeded: std::collections::BTreeSet<Failure>,
    pub sequence: u64,
    /// Deferred dispatches this controller sent, until they are forgotten.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dispatches: Vec<super::deferred::Dispatch>,
    /// Heads whose commit statuses reached GitHub's permanent 1,000-status cap,
    /// keyed by head SHA.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub capped: std::collections::BTreeMap<String, CappedHead>,
    /// Settlement status contexts the flow has written or revoked on each head
    /// commit, keyed by head SHA. Retained after grants leave `live` and
    /// `cleanup` so prior settlement contexts remain excluded from ordinary CI
    /// checks after `settings.settled_context` changes.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub settled_contexts: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    /// The CI reader's verdict on each run of a required check on the head,
    /// by the run's id ([`super::proved`]): GitHub is asked of each run
    /// once. Only the reader's: the landing gate asks again.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub proved: std::collections::BTreeMap<u64, super::RunVerdict>,
}

/// Permanent 1,000-status cap state for one head commit of a PR.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CappedHead {
    /// Status contexts on this head that GitHub permanently refused (HTTP 422).
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub contexts: std::collections::BTreeSet<String>,
    /// Whether the flow has posted its one comment on the PR for this head.
    #[serde(default)]
    pub commented: bool,
}

impl Record {
    /// Whether `(head, context)` already hit GitHub's permanent 1,000-status cap.
    pub fn is_capped(&self, head: &str, context: &str) -> bool {
        self.capped
            .get(head)
            .is_some_and(|c| c.contexts.contains(context))
    }

    /// Whether `head` already hit GitHub's permanent 1,000-status cap on any
    /// settlement status context (current or prior, distinct from the train's
    /// `conary/train` context).
    pub fn is_settlement_capped(&self, head: &str) -> bool {
        self.capped.get(head).is_some_and(|c| {
            c.contexts
                .iter()
                .any(|ctx| !ctx.eq_ignore_ascii_case(crate::train::CONTEXT))
        })
    }

    /// Records a settlement status `context` written or confirmed for `head`,
    /// returning whether `settled_contexts` changed. Ignores empty contexts and
    /// `conary/train`.
    pub(crate) fn note_settled_context(&mut self, head: &str, context: &str) -> bool {
        let context = context.trim();
        if context.is_empty() || context.eq_ignore_ascii_case(crate::train::CONTEXT) {
            return false;
        }
        self.settled_contexts
            .entry(head.to_owned())
            .or_default()
            .insert(context.to_owned())
    }

    /// Returns all known settlement status contexts for `head` across
    /// persisted history (`settled_contexts`), active/cleanup grants, and
    /// recorded status caps (excluding `conary/train`).
    pub fn settlement_contexts(&self, head: &str) -> BTreeSet<String> {
        let mut contexts = BTreeSet::new();
        if let Some(recorded) = self.settled_contexts.get(head) {
            contexts.extend(
                recorded
                    .iter()
                    .filter(|ctx| !ctx.eq_ignore_ascii_case(crate::train::CONTEXT))
                    .cloned(),
            );
        }
        for grant in self.live.iter().chain(&self.cleanup) {
            if grant.head == head && !grant.context.eq_ignore_ascii_case(crate::train::CONTEXT) {
                contexts.insert(grant.context.clone());
            }
        }
        if let Some(capped) = self.capped.get(head) {
            for ctx in &capped.contexts {
                if !ctx.eq_ignore_ascii_case(crate::train::CONTEXT) {
                    contexts.insert(ctx.clone());
                }
            }
        }
        contexts
    }

    /// Whether `live` holds at least one grant for `head`.
    pub fn has_live_head(&self, head: &str) -> bool {
        self.live.iter().any(|g| g.head == head)
    }

    /// Whether `cleanup` holds at least one grant for `head`.
    pub fn has_cleanup_head(&self, head: &str) -> bool {
        self.cleanup.iter().any(|g| g.head == head)
    }

    /// Moves every live grant for `head` into `cleanup`, returning whether any
    /// entry was moved.
    pub(crate) fn demote_live_head(&mut self, head: &str) -> bool {
        let moving: Vec<Grant> = self
            .live
            .iter()
            .filter(|g| g.head == head)
            .cloned()
            .collect();
        let moved = !moving.is_empty();
        for grant in moving {
            self.live.remove(&grant);
            self.cleanup.insert(grant);
        }
        moved
    }

    /// Returns the first reason this record still holds live permissions or
    /// uncleaned state that prevents closing or deleting it, or `None` when
    /// it is clean.
    pub(crate) fn uncleaned_reason(&self) -> Option<&'static str> {
        if !self.live.is_empty() {
            return Some("granted permissions remain in live");
        }
        if !self.cleanup.is_empty() {
            return Some("pending permission cleanup remains");
        }
        if self.landing.is_some() {
            return Some("a landing intent is still recorded");
        }
        if !self.pending.is_empty() {
            return Some("pending landing intents remain");
        }
        if !self.dispatches.is_empty() {
            return Some("deferred dispatches remain");
        }
        None
    }

    /// Whether this record has no granted permissions, pending cleanup,
    /// landing intents, or deferred dispatches remaining.
    pub(crate) fn is_clean(&self) -> bool {
        self.uncleaned_reason().is_none()
    }

    /// Older occupancy snapshots could book cancellation of synthetic IDs.
    /// Only retire that reserved namespace when no real owned work has it.
    pub(crate) fn recover_capacity(&mut self) {
        let before = self.memory.stopping.len();
        self.memory.stopping.retain(|id| {
            !id.starts_with("unreadable-") || self.jobs.iter().any(|w| w.job.id == *id)
        });
        if self.memory.stopping.len() != before && self.memory.stopping.is_empty() {
            self.memory.strikes.remove(&Failure::Stop);
            if self
                .memory
                .retry
                .is_some_and(|(kind, _)| kind == Failure::Stop)
            {
                self.memory.retry = None;
            }
            if self.failed == Some(Failure::Stop) {
                self.failed = None;
                self.failed_why = None;
            }
        }
    }
}
fn record(path: &Path) -> Result<Record> {
    let mut record: Record = load(path)?;
    record.recover_capacity();
    Ok(record)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Landing {
    #[serde(default)]
    pub(crate) permission: Option<crate::ingest::Permission>,
    pub head: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub revision: Option<Revision>,
    pub base: String,
    #[serde(default)]
    pub accepted: bool,
    #[serde(default)]
    pub retry: bool,
}

/// One repository lock covers read/decide/act/save. Dry runs only read files.
pub(crate) struct LocalLock(File);
impl LocalLock {
    #[cfg(test)]
    pub(crate) fn duplicate(&self) -> File {
        self.0.try_clone().unwrap()
    }
    pub(crate) fn take(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        file.try_lock()?;
        Ok(Self(file))
    }
}
impl Drop for LocalLock {
    fn drop(&mut self) {
        // Closing alone leaves a lock alive in duplicated/inherited file
        // descriptions. A completed pass or worker releases it explicitly.
        let _ = self.0.unlock();
    }
}
/// A repository's flow directory under `root`: its records, its lock and its
/// workers' invocations and answers.
pub fn dir(root: &Path, repo: &conary_core::op::Repo) -> PathBuf {
    root.join("flow").join(repo.canonical())
}

/// Refuses symlinks, non-directories, or foreign-owned directories along
/// `<root>/flow/<owner>/<repo>` before `Data::open` creates directories or
/// takes locks, so `Data::open` can never follow a symlinked repo directory.
fn check_flow_dir_chain(root: &Path, repo: &conary_core::op::Repo) -> Result<()> {
    let euid = conary_core::private::euid();
    let canonical = repo.canonical();
    let mut cur = root.join("flow");
    let mut components = vec![cur.clone()];
    for part in canonical.split('/') {
        cur = cur.join(part);
        components.push(cur.clone());
    }
    for path in components {
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(
                    format!("{} must be a directory, not a symlink", path.display()).into(),
                );
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(format!("{} must be a directory", path.display()).into());
            }
            Ok(meta) if meta.uid() != euid => {
                return Err(format!(
                    "{} is owned by uid {}, not this one ({euid})",
                    path.display(),
                    meta.uid()
                )
                .into());
            }
            Ok(_) => {}
        }
    }
    Ok(())
}
/// The PRs with a record in a repository's flow directory `dir`, read
/// without its lock: none when it isn't there yet.
pub(crate) fn records(dir: &Path) -> Result<Vec<u64>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut numbers = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "json")
            && let Some(number) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse().ok())
        {
            numbers.push(number);
        }
    }
    numbers.sort_unstable();
    Ok(numbers)
}
/// Open PR numbers for `repo` under `root`, read without taking the repo lock:
/// from `flow.db` (`READONLY`) when at schema v2, otherwise from legacy files.
pub(crate) fn open_pr_numbers(root: &Path, repo: &conary_core::op::Repo) -> Result<Vec<u64>> {
    if let Some((conn, version)) = store::connect_readonly(root)?
        && version >= 2
    {
        return Ok(store::records::open_prs(&conn, &repo.canonical(), None)?);
    }
    records(&dir(root, repo))
}

pub struct Data {
    repo: String,
    dir: PathBuf,
    conn: Mutex<Connection>,
    _lock: LocalLock,
}
impl Data {
    #[cfg(test)]
    pub(crate) fn duplicate_lock(&self) -> File {
        self._lock.duplicate()
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The repository's directory, its lock taken, and `flow.db` opened at
    /// schema v2 (auto-importing any legacy files on first open). The flow's
    /// temporaries a write stopped before its rename left in it go
    /// ([`conary_core::leftover`]), an hour old: its workers and `cn flow
    /// pause` write in it without the lock.
    pub fn open(root: &Path, repo: &conary_core::op::Repo) -> Result<Self> {
        check_flow_dir_chain(root, repo)?;
        let dir = dir(root, repo);
        fs::create_dir_all(&dir)?;
        let lock = LocalLock::take(&dir.join("lock"))?;
        // Only upkeep: one that can't be swept stays.
        conary_core::leftover::sweep(&dir, is_temporary, conary_core::leftover::STALE);
        let conn = store::connect(root, Open::Create)?;
        Ok(Self {
            repo: repo.canonical(),
            dir,
            conn: Mutex::new(conn),
            _lock: lock,
        })
    }
    /// Open PRs in `flow.db` for this repository (`WHERE repo = ? AND open = 1`),
    /// plus `only` if explicitly requested and present.
    pub(crate) fn open_records(&self, only: Option<u64>) -> Result<Vec<u64>> {
        let conn = self.conn();
        Ok(store::records::open_prs(&conn, &self.repo, only)?)
    }
    /// Every PR stored in `flow.db` for this repository (open or closed).
    pub(crate) fn records(&self) -> Result<Vec<u64>> {
        let conn = self.conn();
        Ok(store::records::all_prs(&conn, &self.repo)?)
    }
    /// The repository's flow directory, which this holds the lock of.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn path(&self, pr: u64) -> PathBuf {
        self.dir.join(format!("{pr}.json"))
    }
    pub fn load(&self, pr: u64) -> Result<Record> {
        let conn = self.conn();
        match store::records::load_json(&conn, &self.repo, pr)? {
            Some(raw) => {
                let mut record: Record = serde_json::from_str(&raw)?;
                record.recover_capacity();
                Ok(record)
            }
            None => Ok(Record::default()),
        }
    }
    pub fn save(&self, pr: u64, record: &Record) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        store::records::save(&tx, &self.repo, pr, record, super::jobs::now())?;
        tx.commit()?;
        Ok(())
    }
    /// Atomically inserts a new worker job row and saves the PR's updated
    /// [`Record`] in one `IMMEDIATE` transaction.
    pub(crate) fn save_with_job(
        &self,
        pr: u64,
        record: &Record,
        job: &store::jobs::NewJob<'_>,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        store::jobs::upsert(&tx, job)?;
        store::records::save(&tx, &self.repo, pr, record, job.updated_at)?;
        tx.commit()?;
        Ok(())
    }
    /// Reconciles `pr_records.open` against GitHub's current open PR list:
    /// reopens any PR back in `open_prs`, marks clean closed PRs `open = 0`
    /// with `closed_at = now`, and updates `last_pass_at:<repo>`.
    pub(crate) fn reconcile_open_set(
        &self,
        open_prs: &BTreeSet<u64>,
        checked_open: &[u64],
        errored: &BTreeSet<u64>,
        now: u64,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        store::records::set_repo_last_pass_at(&tx, &self.repo, now)?;
        for &pr in open_prs {
            store::records::mark_open(&tx, &self.repo, pr, now)?;
        }
        for &pr in checked_open {
            if open_prs.contains(&pr) || errored.contains(&pr) {
                continue;
            }
            let Some(rec) = store::records::load(&tx, &self.repo, pr)? else {
                continue;
            };
            let clean = rec.is_clean() && !store::jobs::has_active_for_pr(&tx, &self.repo, pr)?;
            if clean {
                store::records::mark_closed(&tx, &self.repo, pr, now, now)?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn record_pass_at(&self, pr: u64, pass_at: u64) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        store::records::record_pass_at(&tx, &self.repo, pr, pass_at, super::jobs::now())?;
        tx.commit()?;
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_status(
        &self,
        pr: u64,
        head: &str,
        settled: bool,
        stage: Option<Stage>,
        desc: &str,
        now: u64,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        store::records::record_status(&tx, &self.repo, pr, head, settled, stage, desc, now)?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn record_label_stage(&self, pr: u64, stage: Stage, now: u64) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        store::records::record_label_stage(&tx, &self.repo, pr, stage, now)?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn mark_job_posted(&self, pr: u64, seq: u64, now: u64) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        store::jobs::mark_posted(&tx, &self.repo, pr, seq, now)?;
        tx.commit()?;
        Ok(())
    }
    pub fn job_path(&self, pr: u64, sequence: u64) -> PathBuf {
        self.dir.join(format!("{pr}-{sequence}.job"))
    }
    pub fn read(root: &Path, repo: &conary_core::op::Repo, pr: u64) -> Result<Record> {
        if let Some((conn, version)) = store::connect_readonly(root)?
            && version >= 2
        {
            return match store::records::load_json(&conn, &repo.canonical(), pr)? {
                Some(raw) => {
                    let mut record: Record = serde_json::from_str(&raw)?;
                    record.recover_capacity();
                    Ok(record)
                }
                None => Ok(Record::default()),
            };
        }
        record(&dir(root, repo).join(format!("{pr}.json")))
    }
}
pub(crate) fn load<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}
/// The prefix, random letters and digits, and suffix of every temporary the
/// flow writes a file under before renaming it into place ([`temporary`]).
const TEMPORARY: (&str, usize, &str) = (".tmp", 6, "");

/// A temporary file in `dir`, to write a file whole under before renaming it
/// into place, named as [`is_temporary`] knows it.
pub(crate) fn temporary(dir: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    let (prefix, random, suffix) = TEMPORARY;
    tempfile::Builder::new()
        .prefix(prefix)
        .rand_bytes(random)
        .suffix(suffix)
        .tempfile_in(dir)
}

/// Whether `name` is one [`temporary`] gives: what a write stopped before
/// its rename leaves, and nothing else the flow keeps.
pub(crate) fn is_temporary(name: &str) -> bool {
    let (prefix, random, suffix) = TEMPORARY;
    conary_core::leftover::named(name, prefix, random, suffix)
}

fn staged(path: &Path, value: &impl Serialize) -> Result<tempfile::NamedTempFile> {
    let parent = path.parent().ok_or("state path has no parent")?;
    let mut temp = temporary(parent)?;
    serde_json::to_writer(&mut temp, value)?;
    temp.write_all(b"\n")?;
    temp.as_file().sync_all()?;
    Ok(temp)
}
pub(crate) fn save(path: &Path, value: &impl Serialize) -> Result<()> {
    staged(path, value)?.persist(path)?;
    File::open(path.parent().ok_or("state path has no parent")?)?.sync_all()?;
    Ok(())
}
pub(crate) fn save_once(path: &Path, value: &impl Serialize) -> Result<()> {
    match staged(path, value)?.persist_noclobber(path) {
        Ok(_) => File::open(path.parent().ok_or("state path has no parent")?)?.sync_all()?,
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}
