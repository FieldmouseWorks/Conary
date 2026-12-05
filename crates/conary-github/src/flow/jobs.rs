//! A worker invokes the negotiated runner. A pass only starts or collects it.
mod worker;
use super::persist::{self, Result};
use super::*;
use crate::events::store::{self, jobs as job_store};
use conary_core::plugin::{self, Task};
use rusqlite::TransactionBehavior;
use serde::{Deserialize, Serialize};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Purpose {
    Fix(Kind),
    Judge,
    Proof,
    /// A proof's preparation, which holds no proof slot.
    Prepare,
    /// The stuck role's job, for this reason ([`super::stuck`]).
    Stuck(super::Stuck),
}
impl Purpose {
    /// The plugin kind this work runs.
    pub fn kind(&self) -> conary_core::plugin::Kind {
        use conary_core::plugin::Kind;
        match self {
            Self::Fix(_) => Kind::Fix,
            Self::Judge => Kind::Judge,
            Self::Proof => Kind::Proof,
            Self::Prepare => Kind::Prepare,
            Self::Stuck(_) => Kind::Job,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Work {
    pub purpose: Purpose,
    pub job: Job,
    pub path: PathBuf,
    pub deadline: u64,
    pub posted: bool,
    pub recipes: std::collections::BTreeMap<String, Recipe>,
    /// The tree a proof or its preparation was asked to run on, which its
    /// deadlines are counted against. None for other work, and for work
    /// saved before the flow kept it, which counts toward no tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// A proof its preparation said needs no proof slot, so holds none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub slotless: bool,
    /// A proof's deadline, from its start, and where it came from. None for
    /// other work, and for a proof saved before the flow sized it, whose
    /// deadline was `proof_timeout`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sized: Option<super::durations::Sized>,
    /// The most seconds of waiting for a machine slot its deadline moves
    /// out by: `proof_timeout` when it started. A worker still waiting
    /// when its wait reaches this is lost then ([`Self::runs_out`]). None
    /// for work saved before the cap, which was offered no wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_cap: Option<u64>,
    /// A fix's problems, by index: the review thread each was, which its
    /// answer is a reply on, or None for a problem that isn't a thread.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handed: Vec<Option<String>>,
    /// What publishing this job's answer has sent so far that GitHub
    /// acknowledged, saved as it goes: a later attempt waits to read it
    /// back, and never sends it again.
    #[serde(default, skip_serializing_if = "Sent::is_empty")]
    pub sent: Sent,
}

/// A fix's publication progress: each of its writes, by what it is
/// ("answer 0"), saved before it's sent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sent {
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub writes: std::collections::BTreeMap<String, Attempt>,
}

/// One write's sending: when it was last sent, how many times, and whether
/// GitHub acknowledged it. One not acknowledged may or may not have gone up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    pub at: u64,
    pub tries: u32,
    pub acknowledged: bool,
}
impl Work {
    /// This work's deadline once time spent waiting for a machine slot is
    /// excluded: its deadline moved out by the wait, or, when its wait ran
    /// to its cap, the moment it was lost.
    pub fn effective_deadline(&self, completion: &Completion) -> u64 {
        if self.wait_ran_out(completion) {
            completion.at
        } else {
            self.deadline.saturating_add(completion.waited)
        }
    }

    /// Whether it ended without an answer because its wait for a machine
    /// slot reached its cap: past the cap it is overdue like any work past
    /// its deadline.
    fn wait_ran_out(&self, completion: &Completion) -> bool {
        matches!(completion.result, Some(Err(_)))
            && self.wait_cap.is_some_and(|cap| completion.waited >= cap)
    }

    /// When this work runs out if its worker never answers, from its wait
    /// so far, and the seconds of wait it then counts. Running, its deadline
    /// moved out by what it waited. Waiting, its active clock is paused, so
    /// it runs out only when its wait reaches its cap: read
    /// [`WAIT_ROUNDING`] late, so the flow never cuts short a wait the
    /// worker's runner still allows. Work offered no wait is never paused.
    pub(crate) fn runs_out(&self, wait: &Wait) -> (u64, u64) {
        runs_out_for(self.deadline, self.wait_cap, wait)
    }

    /// Whether this work's invocation reached its deadline: it ended
    /// without an answer by then, whether the worker said so, the plugin
    /// ran out its time, or the worker was lost and the pass said so for it
    /// ([`completion`]). Read from the completion alone, so a dry run
    /// that writes nothing tells it the same.
    pub fn reached_deadline(&self, completion: &Completion) -> bool {
        matches!(completion.result, Some(Err(_)))
            && completion.at >= self.effective_deadline(completion)
    }
}
impl Sent {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}
fn is_zero(n: &u64) -> bool {
    *n == 0
}
/// Time a worker spent waiting for a machine slot, saved beside its job
/// (`<job>.wait`) while any wait occurs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wait {
    /// Seconds spent waiting for a machine slot in completed waits.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub waited: u64,
    /// When the current wait for a machine slot began, if waiting now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_since: Option<u64>,
}
/// When a job with `deadline` and optional `wait_cap` runs out given its
/// [`Wait`] state, and the maximum wait seconds it then counts. Shared between
/// [`Work::runs_out`] and local `cn flow status` reporting so both use the
/// exact same active-clock / wait-cap calculation.
pub(crate) fn runs_out_for(deadline: u64, wait_cap: Option<u64>, wait: &Wait) -> (u64, u64) {
    let running = deadline.saturating_add(wait.waited);
    match (wait.waiting_since, wait_cap) {
        (Some(since), Some(cap)) if since < running => (
            since
                .saturating_add(cap.saturating_sub(wait.waited))
                .saturating_add(WAIT_ROUNDING),
            cap.max(wait.waited),
        ),
        _ => (running, wait.waited),
    }
}

/// How long the flow's whole-second reading of a wait can run past the
/// runner's: `.wait` rounds what was waited up, and when its wait began
/// down, each by under a second.
const WAIT_ROUNDING: u64 = 2;
#[derive(Debug, Serialize, Deserialize)]
pub struct Invocation {
    pub executable: PathBuf,
    pub task: Task,
    #[serde(default)]
    pub choice: Option<plugin::Choice>,
    pub deadline: u64,
    pub response_bytes: usize,
    /// [`Work::wait_cap`]: the plugin is offered the marker of a wait for a
    /// machine slot ([`plugin::WAITING_ENV`]) only with a cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_cap: Option<u64>,
}
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Completion {
    pub at: u64,
    /// Seconds the worker spent waiting for a machine slot before answering.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub waited: u64,
    pub result: Option<std::result::Result<plugin::Response, String>>,
}
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn ceil_secs(d: Duration) -> u64 {
    d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0))
}

#[derive(Clone, Copy)]
enum Outcome {
    Ok,
    Failed,
    TimedOut,
    /// Its wait for a machine slot reached its cap.
    WaitRanOut,
}

/// Returns `(at, waited)` for a worker's [`Completion`] so a valid answer stays
/// within `deadline + waited`, a non-timeout error before the active deadline
/// preserves fractional wait (`ceil_secs`) and never collides with
/// `deadline + waited` to record a false deadline hit, nor rounds up onto
/// `cap` to read as a wait that ran out ([`Work::effective_deadline`]), an
/// actual timeout keeps `at >= deadline + waited`, and a wait that ran out
/// counts its whole cap.
fn completion_timing(
    total: Duration,
    at: u64,
    deadline: u64,
    cap: u64,
    outcome: Outcome,
) -> (u64, u64) {
    let secs = total.as_secs();
    let ceil = ceil_secs(total);
    match outcome {
        Outcome::WaitRanOut => (at, secs.max(cap)),
        Outcome::Ok => {
            let waited = if total.is_zero() {
                0
            } else {
                secs.max(at.saturating_sub(deadline)).min(ceil)
            };
            (at, waited)
        }
        Outcome::Failed => {
            let waited = ceil.min(cap.saturating_sub(1));
            let before_deadline = deadline.saturating_add(waited).saturating_sub(1);
            (at.min(before_deadline), waited)
        }
        Outcome::TimedOut => {
            let waited = if total.is_zero() {
                0
            } else {
                at.saturating_sub(deadline).min(ceil).max(secs)
            };
            (at, waited)
        }
    }
}

/// Workers lock their own invocation: duplicate launches never run it twice.
/// For flow-managed jobs (`<data>/flow/<owner>/<repo>/<pr>-<seq>.job` beside
/// `<data>/flow.db`), all job state is read from and written directly to
/// `flow.db` via SQLite WAL with only an ephemeral `.running` flock on disk.
pub fn worker(path: &Path) -> Result<()> {
    if let Some(loc) = job_store::JobLoc::from_path(path) {
        return worker::run_db(&loc, path);
    }
    worker::run_file(path)
}

pub trait Launch {
    fn launch(&self, path: &Path) -> Result<()>;
}
/// Told when a worker exits, however it ended.
pub type Ended = std::sync::Arc<dyn Fn() + Send + Sync>;
/// The CLI's hidden worker entry, with file-backed output and no inherited pipes.
pub struct Process {
    pub worker: PathBuf,
    /// Told once each worker this launches has exited, answered or not: only
    /// a pass reads its answer, and most workers publish nothing GitHub sends
    /// an event for, so this is how a daemon reads it without waiting on a
    /// deadline.
    pub ended: Option<Ended>,
}
impl Launch for Process {
    fn launch(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Unnamed temporary file for stdout/stderr: zero lingering `.log` files
        // on disk; the final 64 KiB is saved into `jobs.log_tail` on exit.
        let mut log = tempfile::tempfile()?;
        // Ephemeral `.running` flock held by the worker as stdin for its entire
        // lifetime and removed immediately on exit/reap so zero files linger.
        let running_path = path.with_extension("running");
        let running = running_create(path)?;
        running.try_lock()?;
        let mut child = match Command::new(&self.worker)
            .arg("flow-worker")
            .arg(path)
            .stdin(running)
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?)
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                let _ = std::fs::remove_file(&running_path);
                return Err(e.into());
            }
        };
        let path_owned = path.to_path_buf();
        let ended = self.ended.clone();
        std::thread::spawn(move || {
            let _ = child.wait();
            let log_tail = read_log_tail(&mut log);
            finish_exited_worker(
                &path_owned,
                &running_path,
                (!log_tail.is_empty()).then_some(log_tail.as_str()),
            );
            if let Some(ended) = ended {
                ended();
            }
        });
        Ok(())
    }
}

pub(super) fn read_log_tail(file: &mut std::fs::File) -> String {
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return String::new();
    };
    if len == 0 {
        return String::new();
    }
    let start = len.saturating_sub(job_store::LOG_TAIL_MAX as u64);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    if file
        .take((job_store::LOG_TAIL_MAX as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .is_err()
    {
        return String::new();
    }
    job_store::cap_log_tail(&buf)
}

/// Creates/opens the ephemeral `.running` lock file a launched worker holds
/// until it exits.
fn running_create(path: &Path) -> Result<std::fs::File> {
    Ok(std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("running"))?)
}

/// Combines an existing `log_tail` with newly captured `extra` log output,
/// avoiding duplication and capping the result at [`job_store::LOG_TAIL_MAX`].
pub(super) fn merge_log_tails(existing: Option<&str>, extra: &str) -> String {
    let existing = existing.unwrap_or("");
    if extra.is_empty() {
        return existing.to_owned();
    }
    if existing.is_empty() || extra.contains(existing) {
        return job_store::cap_log_tail(extra.as_bytes());
    }
    if existing.contains(extra) {
        return existing.to_owned();
    }
    let mut combined = String::with_capacity(existing.len() + extra.len() + 1);
    combined.push_str(existing);
    if !existing.ends_with('\n') {
        combined.push('\n');
    }
    combined.push_str(extra);
    job_store::cap_log_tail(combined.as_bytes())
}

/// Finalizes an exited worker's DB wait/log state and only unlinks `.running`
/// once a terminal answer is already persisted. When a worker exits without
/// writing an answer (e.g. `SIGKILL` or crash), `waiting_since` is cleared in
/// `flow.db` and the unlocked `.running` file stays on disk as the worker-exit
/// signal until `collect_db` records the lost worker and reaps `.running`.
fn finish_exited_worker(path: &Path, running_path: &Path, log_tail: Option<&str>) {
    if let Some(loc) = job_store::JobLoc::from_path(path) {
        let mut answered = false;
        if let Ok(mut conn) = store::connect_existing_rw(&loc.data)
            && let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate)
        {
            let ts = now();
            let existing = job_store::load(&tx, &loc.repo, loc.pr, loc.seq)
                .ok()
                .flatten();
            if let Some(tail) = log_tail.filter(|t| !t.is_empty()) {
                let prev = existing.as_ref().and_then(|r| r.log_tail.as_deref());
                let merged = merge_log_tails(prev, tail);
                if !merged.is_empty() && prev != Some(merged.as_str()) {
                    let _ =
                        job_store::update_log_tail(&tx, &loc.repo, loc.pr, loc.seq, &merged, ts);
                }
            }
            let _ = job_store::clear_waiting_if_unfinished(&tx, &loc.repo, loc.pr, loc.seq, ts);
            let has_answer = existing.is_some_and(|r| r.answer_json.is_some());
            if tx.commit().is_ok() {
                answered = has_answer;
            }
        }
        if answered {
            let _ = std::fs::remove_file(running_path);
        }
        return;
    }
    if path.with_extension("answer").exists() {
        let _ = std::fs::remove_file(running_path);
    }
}

/// Tells `ended` once the worker launched for `path` has exited, however it
/// ended, from a process that didn't launch it: a daemon started while its
/// predecessor's workers still run. A worker that already exited, or never
/// started, holds nothing, so `ended` hears of it at once without creating a
/// lingering `.running` file.
pub fn watch(path: &Path, ended: Ended) -> Result<()> {
    let path_owned = path.to_path_buf();
    let running_path = path.with_extension("running");
    let running = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&running_path)
    {
        Ok(file) => Some(file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    std::thread::Builder::new().spawn(move || {
        if let Some(running) = running {
            let _ = running.lock();
            let _ = running.unlock();
            finish_exited_worker(&path_owned, &running_path, None);
        }
        ended();
    })?;
    Ok(())
}

/// The invocations saved for a repository that have no answer yet: those whose
/// workers may still be running.
pub fn outstanding(dir: &Path) -> Result<Vec<PathBuf>> {
    if let Some((data, repo)) = job_store::JobLoc::from_dir(dir)
        && let Some((conn, version)) = store::connect_readonly(&data)?
        && version >= 2
    {
        return Ok(job_store::outstanding(&conn, &repo)?
            .into_iter()
            .map(|(pr, seq)| dir.join(format!("{pr}-{seq}.job")))
            .collect());
    }
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut jobs = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "job") && !path.with_extension("answer").exists() {
            jobs.push(path);
        }
    }
    jobs.sort();
    Ok(jobs)
}
pub fn completion(work: &Work, now: u64) -> Result<Completion> {
    collect(work, now, true)
}
pub fn inspect(work: &Work, now: u64) -> Result<Completion> {
    collect(work, now, false)
}
/// A worker's answer that's there and doesn't read, or answers another
/// kind of work, or a stop marker that doesn't say why: a degraded path
/// ([`super::degraded`]), told apart from a failure to act on one.
#[derive(Debug)]
pub struct Unreadable(pub persist::Error);
impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the worker's answer doesn't read: {}", self.0)
    }
}
impl std::error::Error for Unreadable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}
/// Whether an ephemeral `.running` flock is actively held by a live worker
/// process right now (returns `false` when no `.running` file exists or it is
/// unlocked).
pub(crate) fn running_flock_held(path: &Path) -> bool {
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.with_extension("running"))
    else {
        return false;
    };
    match file.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => true,
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(_) => false,
    }
}

/// Removes a stale unlocked `.running` file left behind by a crashed worker
/// or a one-shot pass whose launcher exited before reaping it. Unlinks while
/// holding the flock so a concurrent launcher cannot race.
pub(crate) fn reap_stale_running(path: &Path) {
    use std::os::unix::fs::MetadataExt;
    let running_path = path.with_extension("running");
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&running_path)
    else {
        return;
    };
    if file.try_lock().is_ok() {
        if let Ok(meta) = file.metadata()
            && conary_core::private::identity(&running_path) == Some((meta.dev(), meta.ino()))
        {
            let _ = std::fs::remove_file(&running_path);
        }
        let _ = file.unlock();
    }
}

/// Whether a launched worker process is still alive: `false` only when its
/// `.running` lock file exists and is unlocked, meaning the worker exited.
pub(crate) fn worker_alive(path: &Path) -> bool {
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.with_extension("running"))
    else {
        return true;
    };
    match file.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => true,
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(_) => true,
    }
}

/// Reads a job's [`Invocation`] from `flow.db` (or standalone file).
pub(crate) fn invocation(path: &Path) -> Result<Invocation> {
    if let Some(loc) = job_store::JobLoc::from_path(path)
        && let Some((conn, version)) = store::connect_readonly(&loc.data)?
        && version >= 2
    {
        let row = job_store::load(&conn, &loc.repo, loc.pr, loc.seq)?
            .ok_or_else(|| format!("job {} not found in flow.db", loc.job_id()))?;
        return Ok(serde_json::from_str(&row.request_json)?);
    }
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

/// Whether `work` already has a recorded completion result.
pub(crate) fn has_answer(work: &Work) -> Result<bool> {
    if let Some(loc) = job_store::JobLoc::from_path(&work.path)
        && let Some((conn, version)) = store::connect_readonly(&loc.data)?
        && version >= 2
    {
        let Some(row) = job_store::load(&conn, &loc.repo, loc.pr, loc.seq)? else {
            return Ok(false);
        };
        let Some(raw) = row.answer_json else {
            return Ok(false);
        };
        let answer: Completion = serde_json::from_str(&raw)?;
        return Ok(answer.result.is_some());
    }
    let answer: Completion = persist::load(&work.path.with_extension("answer"))?;
    Ok(answer.result.is_some())
}

fn read_wait(path: &Path, alive: bool) -> std::result::Result<Wait, Unreadable> {
    if let Some(loc) = job_store::JobLoc::from_path(path) {
        let conn = match store::connect_readonly(&loc.data) {
            Ok(Some((c, v))) if v >= 2 => c,
            Ok(_) => return Ok(Wait::default()),
            Err(e) => return Err(Unreadable(Box::new(e))),
        };
        let row = job_store::load(&conn, &loc.repo, loc.pr, loc.seq)
            .map_err(|e| Unreadable(Box::new(e)))?;
        let Some(row) = row else {
            return Ok(Wait::default());
        };
        return Ok(Wait {
            waited: row.summary.waited,
            waiting_since: alive.then_some(row.summary.waiting_since).flatten(),
        });
    }
    let mut wait: Wait = persist::load(&path.with_extension("wait")).map_err(Unreadable)?;
    if !alive {
        wait.waiting_since = None;
    }
    Ok(wait)
}
/// The worker's current machine-slot wait state, ignoring an open wait if a
/// launched worker process has already exited.
pub(crate) fn wait(work: &Work) -> std::result::Result<Wait, Unreadable> {
    read_wait(&work.path, worker_alive(&work.path))
}
/// When a flow pass wakes to read this work if its worker never says it
/// ended: when it runs out ([`Work::runs_out`]), its wait's cap while it
/// waits for a machine slot.
pub(crate) fn wake_deadline(work: &Work) -> u64 {
    work.runs_out(&wait(work).unwrap_or_default()).0
}
/// The worker's answer, read only with its stop marker: what became of it
/// is both.
fn collect(work: &Work, now: u64, mutate: bool) -> Result<Completion> {
    if let Some(loc) = job_store::JobLoc::from_path(&work.path) {
        return collect_db(&loc, work, now, mutate);
    }
    collect_file(work, now, mutate)
}

fn collect_db(loc: &job_store::JobLoc, work: &Work, now: u64, mutate: bool) -> Result<Completion> {
    let Some((conn, version)) = store::connect_readonly(&loc.data)? else {
        return Ok(Completion::default());
    };
    if version < 2 {
        return collect_file(work, now, mutate);
    }
    // Check liveness before reading answer so a worker that writes its answer
    // and exits right after can never look dead without one.
    let alive = worker_alive(&work.path);
    let row =
        job_store::load(&conn, &loc.repo, loc.pr, loc.seq).map_err(|e| Unreadable(Box::new(e)))?;
    let Some(row) = row else {
        return Ok(Completion::default());
    };
    if let Some(reason) = &row.summary.cancel_reason
        && job_store::stop_from_cancel_reason(reason).is_err()
    {
        return Err(Unreadable(Box::new(super::degraded::Unparsed(
            "its stop marker says neither a stop nor its deadline",
        )))
        .into());
    }
    let answer: Completion = match &row.answer_json {
        Some(raw) => serde_json::from_str(raw).map_err(|e| Unreadable(Box::new(e)))?,
        None => Completion::default(),
    };
    if let Some(Ok(response)) = &answer.result
        && response.answer.kind() != Some(work.purpose.kind())
    {
        let unparsed = super::degraded::Unparsed("it answers another kind of work");
        return Err(Unreadable(Box::new(unparsed)).into());
    }
    if answer.result.is_some() {
        let deadline = work.effective_deadline(&answer);
        if answer.at > deadline {
            let timed_out = Completion {
                at: deadline,
                waited: answer.waited,
                result: Some(Err("plugin exceeded deadline or worker was lost".into())),
            };
            if mutate {
                record_timeout_db(loc, &timed_out, true, now)?;
                if !alive {
                    reap_stale_running(&work.path);
                }
            }
            return Ok(timed_out);
        }
        if mutate && !alive {
            reap_stale_running(&work.path);
        }
        return Ok(answer);
    }
    if mutate && !alive && row.summary.waiting_since.is_some() {
        let mut rw = store::connect_existing_rw(&loc.data)?;
        let tx = rw.transaction_with_behavior(TransactionBehavior::Immediate)?;
        job_store::clear_waiting_if_unfinished(&tx, &loc.repo, loc.pr, loc.seq, now)?;
        tx.commit()?;
    }
    let wait = Wait {
        waited: row.summary.waited,
        waiting_since: alive.then_some(row.summary.waiting_since).flatten(),
    };
    let (deadline, waited) = work.runs_out(&wait);
    if now >= deadline {
        let timed_out = Completion {
            at: deadline,
            waited,
            result: Some(Err("plugin exceeded deadline or worker was lost".into())),
        };
        if mutate {
            record_timeout_db(loc, &timed_out, false, now)?;
            if !alive {
                reap_stale_running(&work.path);
            }
        }
        return Ok(timed_out);
    }
    Ok(answer)
}

fn record_timeout_db(
    loc: &job_store::JobLoc,
    timed_out: &Completion,
    override_late: bool,
    now: u64,
) -> Result<()> {
    let mut conn = store::connect_existing_rw(&loc.data)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    job_store::cancel_once(&tx, &loc.repo, loc.pr, loc.seq, "deadline", now)?;
    let json = serde_json::to_string(timed_out)?;
    job_store::record_timeout(
        &tx,
        &loc.repo,
        loc.pr,
        loc.seq,
        timed_out.at,
        timed_out.waited,
        &json,
        override_late,
        now,
    )?;
    tx.commit()?;
    Ok(())
}

fn collect_file(work: &Work, now: u64, mutate: bool) -> Result<Completion> {
    stopped(work)?;
    // Check liveness before reading `.answer` so a worker that writes its
    // answer and exits right after can never look dead without one.
    let alive = worker_alive(&work.path);
    let answer: Completion =
        persist::load(&work.path.with_extension("answer")).map_err(Unreadable)?;
    // The runner refuses an answer to another kind of work, so one here is
    // an answer file that says something it never wrote.
    if let Some(Ok(response)) = &answer.result
        && response.answer.kind() != Some(work.purpose.kind())
    {
        let unparsed = super::degraded::Unparsed("it answers another kind of work");
        return Err(Unreadable(Box::new(unparsed)).into());
    }
    if answer.result.is_some() {
        let deadline = work.effective_deadline(&answer);
        if answer.at > deadline {
            let timed_out = Completion {
                at: deadline,
                waited: answer.waited,
                result: Some(Err("plugin exceeded deadline or worker was lost".into())),
            };
            if mutate {
                mark(work, DEADLINE)?;
                persist::save_once(&work.path.with_extension("answer"), &timed_out)?;
                if !alive {
                    reap_stale_running(&work.path);
                }
            }
            return Ok(timed_out);
        }
        if mutate && !alive {
            reap_stale_running(&work.path);
        }
        return Ok(answer);
    }
    let (deadline, waited) = work.runs_out(&read_wait(&work.path, alive)?);
    if now >= deadline {
        let timed_out = Completion {
            at: deadline,
            waited,
            result: Some(Err("plugin exceeded deadline or worker was lost".into())),
        };
        if mutate {
            mark(work, DEADLINE)?;
            persist::save_once(&work.path.with_extension("answer"), &timed_out)?;
            if !alive {
                reap_stale_running(&work.path);
            }
        }
        return Ok(timed_out);
    }
    Ok(answer)
}
/// Ask the worker to stop, recording why. The first reason asked stays.
pub fn cancel(work: &Work, why: super::pause::Stop) -> Result<()> {
    if let Some(loc) = job_store::JobLoc::from_path(&work.path) {
        let mut conn = store::connect_existing_rw(&loc.data)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        job_store::cancel_once(
            &tx,
            &loc.repo,
            loc.pr,
            loc.seq,
            job_store::cancel_reason_from_stop(why),
            now(),
        )?;
        tx.commit()?;
        return Ok(());
    }
    mark(work, why.marker())
}
/// The marker a worker stopped at its deadline has.
const DEADLINE: &[u8] = b"deadline\n";
/// Why a worker was asked to stop, if it was asked as a stop rather than at
/// its deadline. A marker that can't be read, or that says neither, is
/// [`Unreadable`].
pub(crate) fn stopped(work: &Work) -> std::result::Result<Option<super::pause::Stop>, Unreadable> {
    if let Some(loc) = job_store::JobLoc::from_path(&work.path) {
        let conn = match store::connect_readonly(&loc.data) {
            Ok(Some((c, v))) if v >= 2 => c,
            Ok(_) => return Ok(None),
            Err(e) => return Err(Unreadable(Box::new(e))),
        };
        let row = job_store::load(&conn, &loc.repo, loc.pr, loc.seq)
            .map_err(|e| Unreadable(Box::new(e)))?;
        let Some(reason) = row.and_then(|r| r.summary.cancel_reason) else {
            return Ok(None);
        };
        return job_store::stop_from_cancel_reason(&reason).map_err(|()| {
            Unreadable(Box::new(super::degraded::Unparsed(
                "its stop marker says neither a stop nor its deadline",
            )))
        });
    }
    let marker = match std::fs::read(work.path.with_extension("cancel")) {
        Ok(marker) => marker,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Unreadable(e.into())),
    };
    match super::pause::Stop::from_marker(&marker) {
        Some(stop) => Ok(Some(stop)),
        None if marker == DEADLINE => Ok(None),
        None => Err(Unreadable(Box::new(super::degraded::Unparsed(
            "its stop marker says neither a stop nor its deadline",
        )))),
    }
}
/// Write the worker's cancellation marker whole, unless one is already
/// there: the runner reads only that it exists, the flow what it says.
fn mark(work: &Work, marker: &[u8]) -> Result<()> {
    use std::io::Write;
    let path = work.path.with_extension("cancel");
    let mut temp = super::persist::temporary(path.parent().ok_or("job path has no parent")?)?;
    temp.write_all(marker)?;
    temp.as_file().sync_all()?;
    match temp.persist_noclobber(&path) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
pub(crate) mod test_db {
    use super::*;

    /// Reads raw `answer_json` from `flow.db` (or `.answer` file if standalone).
    pub(crate) fn read_answer_raw(path: &Path) -> Option<String> {
        if let Some(loc) = job_store::JobLoc::from_path(path) {
            let (conn, _) = store::connect_readonly(&loc.data).unwrap()?;
            return rusqlite::OptionalExtension::optional(conn.query_row(
                "SELECT answer_json FROM jobs WHERE repo = ?1 AND pr = ?2 AND seq = ?3",
                rusqlite::params![loc.repo, loc.pr as i64, loc.seq as i64],
                |row| row.get::<_, Option<String>>(0),
            ))
            .unwrap()
            .flatten();
        }
        std::fs::read_to_string(path.with_extension("answer")).ok()
    }

    /// Reads and parses `Completion` from `flow.db` (or `.answer` file).
    pub(crate) fn read_answer(path: &Path) -> Completion {
        serde_json::from_str(&read_answer_raw(path).expect("answer present")).unwrap()
    }

    /// Writes raw `answer_json` into `flow.db` (replacing any existing answer,
    /// including corrupt JSON for degraded-path tests).
    pub(crate) fn write_answer_raw(path: &Path, raw: &str, state: &str, ended_at: u64) {
        if let Some(loc) = job_store::JobLoc::from_path(path) {
            let conn = store::connect_existing_rw(&loc.data).unwrap();
            let updated = conn
                .execute(
                    "UPDATE jobs SET answer_json = ?1, state = ?2, ended_at = ?3, waiting_since = NULL, updated_at = ?4
                     WHERE repo = ?5 AND pr = ?6 AND seq = ?7",
                    rusqlite::params![
                        raw,
                        state,
                        ended_at as i64,
                        now() as i64,
                        loc.repo,
                        loc.pr as i64,
                        loc.seq as i64,
                    ],
                )
                .unwrap();
            if updated == 0 {
                // Insert a synthetic job row if the test constructed a `Work` without `Pass::start`.
                let req = r#"{"executable":"/bin/true","task":{"kind":"describe"},"choice":null,"deadline":0,"response_bytes":65536}"#;
                job_store::upsert(
                    &conn,
                    &job_store::NewJob {
                        repo: &loc.repo,
                        pr: loc.pr,
                        seq: loc.seq,
                        purpose: "proof",
                        state,
                        started_at: 0,
                        ended_at: Some(ended_at),
                        deadline: 0,
                        wait_cap: None,
                        waited: 0,
                        waiting_since: None,
                        posted: false,
                        request_json: req,
                        answer_json: Some(raw),
                        cancel_reason: None,
                        log_tail: None,
                        updated_at: now(),
                    },
                )
                .unwrap();
            }
            return;
        }
        std::fs::write(path.with_extension("answer"), raw).unwrap();
    }

    /// Writes a typed `Completion` into `flow.db` (or `.answer` file).
    pub(crate) fn write_answer(path: &Path, completion: &Completion) {
        let state = match &completion.result {
            Some(Ok(_)) => "done",
            Some(Err(_)) => "failed",
            None => "running",
        };
        write_answer_raw(
            path,
            &serde_json::to_string(completion).unwrap(),
            state,
            completion.at,
        );
    }

    /// Reads `cancel_reason` from `flow.db` (or `.cancel` file).
    pub(crate) fn read_cancel(path: &Path) -> Option<String> {
        if let Some(loc) = job_store::JobLoc::from_path(path) {
            let (conn, _) = store::connect_readonly(&loc.data).unwrap()?;
            return job_store::load(&conn, &loc.repo, loc.pr, loc.seq)
                .unwrap()
                .and_then(|r| r.summary.cancel_reason);
        }
        std::fs::read_to_string(path.with_extension("cancel"))
            .ok()
            .map(|s| s.trim_end().to_owned())
    }

    /// Writes `cancel_reason` into `flow.db` (allowing arbitrary strings for
    /// corrupt-marker tests).
    pub(crate) fn write_cancel_raw(path: &Path, reason: &str) {
        if let Some(loc) = job_store::JobLoc::from_path(path) {
            let conn = store::connect_existing_rw(&loc.data).unwrap();
            conn.execute(
                "UPDATE jobs SET cancel_reason = ?1, updated_at = ?2
                 WHERE repo = ?3 AND pr = ?4 AND seq = ?5",
                rusqlite::params![
                    reason,
                    now() as i64,
                    loc.repo,
                    loc.pr as i64,
                    loc.seq as i64
                ],
            )
            .unwrap();
            return;
        }
        std::fs::write(path.with_extension("cancel"), format!("{reason}\n")).unwrap();
    }

    /// Writes `Wait` into `flow.db` (or `.wait` file).
    pub(crate) fn write_wait(path: &Path, wait: &Wait) {
        if let Some(loc) = job_store::JobLoc::from_path(path) {
            let conn = store::connect_existing_rw(&loc.data).unwrap();
            conn.execute(
                "UPDATE jobs SET waited = ?1, waiting_since = ?2, updated_at = ?3
                 WHERE repo = ?4 AND pr = ?5 AND seq = ?6",
                rusqlite::params![
                    wait.waited as i64,
                    wait.waiting_since.map(|v| v as i64),
                    now() as i64,
                    loc.repo,
                    loc.pr as i64,
                    loc.seq as i64,
                ],
            )
            .unwrap();
            return;
        }
        std::fs::write(
            path.with_extension("wait"),
            serde_json::to_vec(wait).unwrap(),
        )
        .unwrap();
    }

    /// Corrupts `record_json` directly in `flow.db` for degraded-record tests.
    pub(crate) fn corrupt_record(root: &Path, repo: &str, pr: u64, bad_json: &str) {
        let conn = store::connect_existing_rw(root).unwrap();
        conn.execute(
            "INSERT INTO pr_records (repo, pr, open, sequence, record_json, updated_at)
             VALUES (?1, ?2, 1, 0, ?3, ?4)
             ON CONFLICT (repo, pr) DO UPDATE SET record_json = excluded.record_json",
            rusqlite::params![repo.to_lowercase(), pr as i64, bad_json, now() as i64],
        )
        .unwrap();
    }

    pub(crate) fn read_record_raw(root: &Path, repo: &str, pr: u64) -> String {
        let (conn, _) = store::connect_readonly(root).unwrap().unwrap();
        store::records::load_json(&conn, repo, pr).unwrap().unwrap()
    }

    pub(crate) fn clear_answer(path: &Path) {
        if let Some(loc) = job_store::JobLoc::from_path(path) {
            let conn = store::connect_existing_rw(&loc.data).unwrap();
            conn.execute(
                "UPDATE jobs SET answer_json = NULL, ended_at = NULL, state = 'running', updated_at = ?1
                 WHERE repo = ?2 AND pr = ?3 AND seq = ?4",
                rusqlite::params![now() as i64, loc.repo, loc.pr as i64, loc.seq as i64],
            )
            .unwrap();
            return;
        }
        let _ = std::fs::remove_file(path.with_extension("answer"));
    }

    pub(crate) fn clear_cancel(path: &Path) {
        if let Some(loc) = job_store::JobLoc::from_path(path) {
            let conn = store::connect_existing_rw(&loc.data).unwrap();
            conn.execute(
                "UPDATE jobs SET cancel_reason = NULL, updated_at = ?1
                 WHERE repo = ?2 AND pr = ?3 AND seq = ?4",
                rusqlite::params![now() as i64, loc.repo, loc.pr as i64, loc.seq as i64],
            )
            .unwrap();
            return;
        }
        let _ = std::fs::remove_file(path.with_extension("cancel"));
    }

    pub(crate) fn rewrite_request(path: &Path, json: &str) {
        if let Some(loc) = job_store::JobLoc::from_path(path) {
            let conn = store::connect_existing_rw(&loc.data).unwrap();
            conn.execute(
                "UPDATE jobs SET request_json = ?1, updated_at = ?2
                 WHERE repo = ?3 AND pr = ?4 AND seq = ?5",
                rusqlite::params![json, now() as i64, loc.repo, loc.pr as i64, loc.seq as i64],
            )
            .unwrap();
            return;
        }
        std::fs::write(path, json).unwrap();
    }

    pub(crate) fn copy_job(from: &Path, to: &Path) {
        if let (Some(src), Some(dst)) = (
            job_store::JobLoc::from_path(from),
            job_store::JobLoc::from_path(to),
        ) {
            let conn = store::connect_existing_rw(&src.data).unwrap();
            let row = job_store::load(&conn, &src.repo, src.pr, src.seq)
                .unwrap()
                .unwrap();
            job_store::upsert(
                &conn,
                &job_store::NewJob {
                    repo: &dst.repo,
                    pr: dst.pr,
                    seq: dst.seq,
                    purpose: &row.summary.purpose,
                    state: &row.summary.state,
                    started_at: row.summary.started_at,
                    ended_at: row.summary.ended_at,
                    deadline: row.summary.deadline,
                    wait_cap: row.summary.wait_cap,
                    waited: row.summary.waited,
                    waiting_since: row.summary.waiting_since,
                    posted: row.summary.posted,
                    request_json: &row.request_json,
                    answer_json: row.answer_json.as_deref(),
                    cancel_reason: row.summary.cancel_reason.as_deref(),
                    log_tail: row.log_tail.as_deref(),
                    updated_at: now(),
                },
            )
            .unwrap();
            return;
        }
        std::fs::copy(from, to).unwrap();
    }

    pub(crate) fn corrupt_wait(path: &Path) {
        if let Some(loc) = job_store::JobLoc::from_path(path) {
            let conn = store::connect_existing_rw(&loc.data).unwrap();
            conn.execute(
                "UPDATE jobs SET waiting_since = -1, updated_at = ?1
                 WHERE repo = ?2 AND pr = ?3 AND seq = ?4",
                rusqlite::params![now() as i64, loc.repo, loc.pr as i64, loc.seq as i64],
            )
            .unwrap();
            return;
        }
        std::fs::write(path.with_extension("wait"), b"{not json").unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_slot_wait_rounds_up_for_live_deadlines() {
        assert_eq!(ceil_secs(Duration::ZERO), 0);
        assert_eq!(ceil_secs(Duration::from_secs(2)), 2);
        assert_eq!(ceil_secs(Duration::from_millis(1_900)), 2);
        assert_eq!(ceil_secs(Duration::from_millis(1)), 1);

        // Passing near a deadline after a 1.9s wait uses at most ceil (2s).
        assert_eq!(
            completion_timing(Duration::from_millis(1_900), 102, 100, 10_800, Outcome::Ok),
            (102, 2)
        );
        assert_eq!(
            completion_timing(Duration::from_millis(1_900), 101, 100, 10_800, Outcome::Ok),
            (101, 1)
        );
        // A non-timeout error before the active deadline preserves ceil (2s)
        // and stays strictly below `deadline + waited`, never counting as a
        // deadline hit.
        assert_eq!(
            completion_timing(
                Duration::from_millis(1_900),
                101,
                100,
                10_800,
                Outcome::Failed
            ),
            (101, 2)
        );
        assert_eq!(
            completion_timing(
                Duration::from_millis(1_900),
                102,
                100,
                10_800,
                Outcome::Failed
            ),
            (101, 2)
        );
        // An actual timeout keeps `at >= deadline + waited`.
        assert_eq!(
            completion_timing(
                Duration::from_millis(1_900),
                101,
                100,
                10_800,
                Outcome::TimedOut
            ),
            (101, 1)
        );
        assert_eq!(
            completion_timing(
                Duration::from_millis(1_900),
                102,
                100,
                10_800,
                Outcome::TimedOut
            ),
            (102, 2)
        );
        assert_eq!(
            completion_timing(Duration::ZERO, 101, 100, 10_800, Outcome::Ok),
            (101, 0)
        );
        // A non-timeout error whose wait rounds up onto the cap never reads
        // as a wait that ran out.
        assert_eq!(
            completion_timing(Duration::from_millis(9_500), 101, 100, 10, Outcome::Failed),
            (101, 9)
        );
        // A wait that ran out counts its whole cap.
        assert_eq!(
            completion_timing(Duration::from_secs(10), 60, 100, 10, Outcome::WaitRanOut),
            (60, 10)
        );
    }

    fn work(deadline: u64, wait_cap: Option<u64>) -> Work {
        Work {
            purpose: Purpose::Proof,
            job: Job {
                id: "3-1".into(),
                revision: Revision {
                    head: "h".into(),
                    base: "b".into(),
                    description: String::new(),
                },
                state: JobState::Running,
                started: 0,
                repeated: false,
            },
            path: "3-1.job".into(),
            deadline,
            posted: false,
            recipes: Default::default(),
            tree: None,
            slotless: false,
            sized: None,
            wait_cap,
            handed: Vec::new(),
            sent: Default::default(),
        }
    }

    /// Issue #679: waiting pauses the deadline only until the wait reaches
    /// its cap, read late by the flow's rounding; running, the deadline is
    /// moved out by what was waited; work offered no wait never pauses.
    #[test]
    fn work_runs_out_at_its_deadline_or_its_wait_cap() {
        let capped = work(1_200, Some(10_800));
        let waiting = |waited, since| Wait {
            waited,
            waiting_since: Some(since),
        };
        assert_eq!(
            capped.runs_out(&waiting(0, 0)),
            (10_800 + WAIT_ROUNDING, 10_800)
        );
        assert_eq!(
            capped.runs_out(&waiting(2_000, 3_000)),
            (3_000 + 8_800 + WAIT_ROUNDING, 10_800)
        );
        let ran = Wait {
            waited: 2_000,
            waiting_since: None,
        };
        assert_eq!(capped.runs_out(&ran), (3_200, 2_000));
        // A wait begun past the deadline never pauses it.
        assert_eq!(capped.runs_out(&waiting(0, 1_200)), (1_200, 0));
        assert_eq!(work(1_200, None).runs_out(&waiting(0, 0)), (1_200, 0));

        // Lost at the cap, it reached its deadline then; an ordinary
        // failure with less wait didn't.
        let lost = Completion {
            at: 10_802,
            waited: 10_800,
            result: Some(Err("lost".into())),
        };
        assert_eq!(capped.effective_deadline(&lost), 10_802);
        assert!(capped.reached_deadline(&lost));
        let failed = Completion {
            at: 3_000,
            waited: 2_000,
            result: Some(Err("failed".into())),
        };
        assert_eq!(capped.effective_deadline(&failed), 3_200);
        assert!(!capped.reached_deadline(&failed));
        // Work saved before the cap never reads a failure as one.
        let old = Completion {
            at: 600,
            waited: 0,
            result: Some(Err("failed".into())),
        };
        assert!(!work(1_200, None).reached_deadline(&old));
    }
}
