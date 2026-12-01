//! Mutable flow state is private local data, never ledger history.
use super::*;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub(super) mod judge_issuance;
pub(super) mod proof_plan;
pub(super) mod step;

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

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Record {
    #[serde(default)]
    pub live: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub cleanup: std::collections::BTreeSet<String>,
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

    /// Older occupancy snapshots could book cancellation of synthetic IDs.
    /// Only retire that reserved namespace when no real owned work has it.
    fn recover_capacity(&mut self) {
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
pub struct Data {
    dir: PathBuf,
    _lock: LocalLock,
}
impl Data {
    #[cfg(test)]
    pub(crate) fn duplicate_lock(&self) -> File {
        self._lock.duplicate()
    }

    /// The repository's directory, its lock taken. The flow's temporaries
    /// a write stopped before its rename left in it go
    /// ([`conary_core::leftover`]), an hour old: its workers and `cn flow
    /// pause` write in it without the lock.
    pub fn open(root: &Path, repo: &conary_core::op::Repo) -> Result<Self> {
        let dir = dir(root, repo);
        fs::create_dir_all(&dir)?;
        let lock = LocalLock::take(&dir.join("lock"))?;
        // Only upkeep: one that can't be swept stays.
        conary_core::leftover::sweep(&dir, is_temporary, conary_core::leftover::STALE);
        Ok(Self { dir, _lock: lock })
    }
    pub(crate) fn records(&self) -> Result<Vec<u64>> {
        records(&self.dir)
    }
    /// The repository's flow directory, which this holds the lock of.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn path(&self, pr: u64) -> PathBuf {
        self.dir.join(format!("{pr}.json"))
    }
    pub fn load(&self, pr: u64) -> Result<Record> {
        record(&self.path(pr))
    }
    pub fn save(&self, pr: u64, record: &Record) -> Result<()> {
        save(&self.path(pr), record)
    }
    pub fn job_path(&self, pr: u64, sequence: u64) -> PathBuf {
        self.dir.join(format!("{pr}-{sequence}.job"))
    }
    pub fn read(root: &Path, repo: &conary_core::op::Repo, pr: u64) -> Result<Record> {
        record(
            &root
                .join("flow")
                .join(repo.canonical())
                .join(format!("{pr}.json")),
        )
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
