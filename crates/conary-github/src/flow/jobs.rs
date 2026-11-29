//! A worker invokes the negotiated runner. A pass only starts or collects it.
use super::persist::{self, Result};
use super::*;
use conary_core::plugin::{self, Limits, Plugin, Task};
use serde::{Deserialize, Serialize};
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
        let running = self.deadline.saturating_add(wait.waited);
        match (wait.waiting_since, self.wait_cap) {
            (Some(since), Some(cap)) if since < running => (
                since
                    .saturating_add(cap.saturating_sub(wait.waited))
                    .saturating_add(WAIT_ROUNDING),
                cap.max(wait.waited),
            ),
            _ => (running, wait.waited),
        }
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
pub fn worker(path: &Path) -> Result<()> {
    let _lock = persist::LocalLock::take(&path.with_extension("lock"))?;
    if path.with_extension("answer").exists() {
        return Ok(());
    }
    let invocation: Invocation = serde_json::from_slice(&std::fs::read(path)?)?;
    let wait_file = path.with_extension("wait");
    let marker = path.with_extension("waiting");
    let mut total_waited = Duration::ZERO;
    let result = (|| {
        let remaining = invocation.deadline.saturating_sub(now());
        if remaining == 0 {
            return Err(plugin::EXCEEDED_DEADLINE.into());
        }
        let limits = Limits {
            deadline: Duration::from_secs(remaining),
            response_bytes: invocation.response_bytes,
        };
        let plugin = Plugin::describe_cancellable(
            &invocation.executable,
            limits,
            Some(&path.with_extension("cancel")),
        )
        .map_err(|e| e.to_string())?;
        let remaining = invocation.deadline.saturating_sub(now());
        if remaining == 0 {
            return Err(plugin::EXCEEDED_DEADLINE.into());
        }
        // Describe and call share an absolute deadline.
        let plugin = plugin.with_deadline(Duration::from_secs(remaining));
        let cancel = path.with_extension("cancel");
        // Work offered no wait gets no marker: its deadline never pauses.
        let Some(cap) = invocation.wait_cap else {
            return plugin
                .call_with(
                    invocation.task,
                    invocation.choice,
                    plugin::Context::Fresh,
                    Some(&cancel),
                )
                .map_err(|e| e.to_string());
        };
        let mut on_change =
            |waiting: bool, waited: Duration| -> std::result::Result<(), plugin::Failure> {
                total_waited = waited;
                let state = Wait {
                    // Round fractional waited time up so `collect` and
                    // `wake_deadline` never cut a still-valid worker short.
                    waited: ceil_secs(waited),
                    waiting_since: waiting.then(now),
                };
                persist::save(&wait_file, &state)
                    .map_err(|e| plugin::Failure(format!("failed to persist wait state: {e}")))
            };
        let mut watch = plugin::WaitWatch {
            marker: &marker,
            cap: Duration::from_secs(cap),
            on_change: &mut on_change,
        };
        plugin
            .call_watched(
                invocation.task,
                invocation.choice,
                plugin::Context::Fresh,
                Some(&cancel),
                Some(&mut watch),
            )
            .map_err(|e| e.to_string())
    })();
    let outcome = match &result {
        Ok(_) => Outcome::Ok,
        Err(why) if why == plugin::EXCEEDED_WAIT => Outcome::WaitRanOut,
        Err(why)
            if why == plugin::EXCEEDED_DEADLINE
                || std::fs::read(path.with_extension("cancel")).is_ok_and(|m| m == DEADLINE) =>
        {
            Outcome::TimedOut
        }
        Err(_) => Outcome::Failed,
    };
    let (at, waited) = completion_timing(
        total_waited,
        now(),
        invocation.deadline,
        invocation.wait_cap.unwrap_or(0),
        outcome,
    );
    let _ = std::fs::remove_file(&marker);
    persist::save_once(
        &path.with_extension("answer"),
        &Completion {
            at,
            waited,
            result: Some(result),
        },
    )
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
        let log = std::fs::File::create(path.with_extension("log"))?;
        // Locked before the worker exists, and held by it as its standard
        // input, which it never reads, until it exits: so a daemon that
        // didn't launch it still sees it end (`watch`).
        let running = running(path)?;
        running.try_lock()?;
        let mut child = Command::new(&self.worker)
            .arg("flow-worker")
            .arg(path)
            .stdin(running)
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        // Reap fast workers while a large pass is still running. Rust does
        // not wait for detached threads when the invoking CLI exits.
        let ended = self.ended.clone();
        std::thread::spawn(move || {
            let _ = child.wait();
            if let Some(ended) = ended {
                ended();
            }
        });
        Ok(())
    }
}
/// The lock a launched worker holds from before it starts until it exits.
fn running(path: &Path) -> Result<std::fs::File> {
    Ok(std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("running"))?)
}
/// Tells `ended` once the worker launched for `path` has exited, however it
/// ended, from a process that didn't launch it: a daemon started while its
/// predecessor's workers still run. A worker that already exited, or never
/// started, holds nothing, so `ended` hears of it at once.
pub fn watch(path: &Path, ended: Ended) -> Result<()> {
    let running = running(path)?;
    std::thread::Builder::new().spawn(move || {
        let _ = running.lock();
        let _ = running.unlock();
        ended();
    })?;
    Ok(())
}
/// The invocations saved in a repository's flow directory that have no
/// answer yet: those whose workers may still be running.
pub fn outstanding(dir: &Path) -> Result<Vec<PathBuf>> {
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
/// Whether a launched worker process is still alive: `false` only when its
/// `.running` lock file exists and is unlocked, meaning the worker exited.
fn worker_alive(path: &Path) -> bool {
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
fn read_wait(path: &Path, alive: bool) -> std::result::Result<Wait, Unreadable> {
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
            }
            return Ok(timed_out);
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
        }
        return Ok(timed_out);
    }
    Ok(answer)
}
/// Ask the worker to stop, recording why. The first reason asked stays.
pub fn cancel(work: &Work, why: super::pause::Stop) -> Result<()> {
    mark(work, why.marker())
}
/// The marker a worker stopped at its deadline has.
const DEADLINE: &[u8] = b"deadline\n";
/// Why a worker was asked to stop, if it was asked as a stop rather than at
/// its deadline. A marker that can't be read, or that says neither, is
/// [`Unreadable`].
pub(crate) fn stopped(work: &Work) -> std::result::Result<Option<super::pause::Stop>, Unreadable> {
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
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().ok_or("job path has no parent")?)?;
    temp.write_all(marker)?;
    temp.as_file().sync_all()?;
    match temp.persist_noclobber(&path) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.into()),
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
