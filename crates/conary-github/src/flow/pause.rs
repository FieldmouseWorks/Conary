//! The flow's off switch: a pause, the machine's or a repository's. Each is
//! a file in the flow's data directory, written and removed by `cn flow
//! pause` and `cn flow resume` with no pass, conaryd, GitHub, build or
//! deploy, and read by every pass before each decision and again before each
//! effect, the machine's first. A paused PR, like a held one, vacates: its
//! live workers get cancellation markers independently of its next
//! intention, which frees their proof slots, its deferred runs are asked to
//! stop by its decisions, and nothing new starts. What they finished stays,
//! so a resume redoes nothing. While the machine is paused, conaryd starts a
//! repository's pass only while it has work to take off ([`vacating`]), so
//! a drained machine asks GitHub nothing.
use super::persist::{self, Result};
use conary_core::op::Repo;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// What a pause covers. A narrower scope is another variant, never a second
/// pause.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Scope {
    /// Every PR of every repository the machine's flow runs.
    Machine,
    /// Every PR of the repository.
    Repository,
}

/// A pause in effect, as `cn flow pause` wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pause {
    pub scope: Scope,
    /// Why, in the words of whoever paused it.
    pub reason: String,
    /// When it was written, in Unix seconds.
    pub at: u64,
}
impl Pause {
    /// Whether it stops this PR. Every scope there is covers every PR.
    pub fn covers(&self, _pr: u64) -> bool {
        match self.scope {
            Scope::Machine | Scope::Repository => true,
        }
    }
}

fn path(root: &Path, repo: &Repo) -> PathBuf {
    persist::dir(root, repo).join("pause")
}

/// The machine's pause file. Beside the repositories' owners' directories
/// in `flow/` ([`persist::dir`]), under a name with a dot, which no GitHub
/// login has, so no owner's directory is ever it.
fn machine_path(root: &Path) -> PathBuf {
    root.join("flow").join("machine.pause")
}

fn load(path: &Path) -> Result<Option<Pause>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn remove(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    std::fs::File::open(path.parent().ok_or("a pause file has no directory")?)?.sync_all()?;
    Ok(())
}

/// The pause in effect for the repository, if one is: the machine's, read
/// first, or else its own. A pause that can't be read, either one, is an
/// error, never no pause.
pub fn read(root: &Path, repo: &Repo) -> Result<Option<Pause>> {
    match read_machine(root)? {
        Some(pause) => Ok(Some(pause)),
        None => load(&path(root, repo)),
    }
}

/// The machine's pause, if one is in effect. One that can't be read is an
/// error, never no pause.
pub fn read_machine(root: &Path) -> Result<Option<Pause>> {
    load(&machine_path(root))
}

/// Pause the repository. Always allowed: it takes no lock, so a pass that
/// holds the repository's lock doesn't keep it off, and that pass sees it at
/// its next decision or effect. A second pause replaces the first.
pub fn pause(root: &Path, repo: &Repo, pause: &Pause) -> Result<()> {
    std::fs::create_dir_all(persist::dir(root, repo))?;
    persist::save(&path(root, repo), pause)
}

/// Pause every repository the machine's flow runs, as [`pause`] does one.
/// A pause of one is kept beneath it and is in effect again once the
/// machine's is lifted.
pub fn pause_machine(root: &Path, pause: &Pause) -> Result<()> {
    let path = machine_path(root);
    std::fs::create_dir_all(
        path.parent()
            .ok_or("the machine's pause has no directory")?,
    )?;
    persist::save(&path, pause)
}

/// Lift the repository's pause, if it has one. The next pass carries on
/// from each PR's saved state. The machine's pause, if any, stays.
pub fn resume(root: &Path, repo: &Repo) -> Result<()> {
    remove(&path(root, repo))
}

/// Lift the machine's pause, if it has one. A paused machine's conaryd
/// started no pass and booked nothing, so nothing wakes at this: the next
/// kick, delivery or restart does, and each repository's pass then carries
/// on from its PRs' saved state.
pub fn resume_machine(root: &Path) -> Result<()> {
    remove(&machine_path(root))
}

/// Refuse a command's effect on these repositories while the machine or
/// any of them is paused, or a pause there can't be read: for the commands
/// that act beside the flow, as a pass's effects are refused.
pub fn refuse(root: &Path, repos: &[Repo]) -> Result<()> {
    if read_machine(root)?.is_some() {
        return Err(Box::new(Paused));
    }
    for repo in repos {
        if load(&path(root, repo))?.is_some() {
            return Err(Box::new(Paused));
        }
    }
    Ok(())
}

/// Whether the repository has work a pass would take off while it's
/// paused, as its saved records say, read without its lock and without
/// GitHub: a worker running that no stop was asked of, a permission granted
/// (a train seat among them) or one whose revocation is owed, a merge
/// submitted and not yet recorded, or a deferred run no stop was asked of.
/// A deferred run whose finish only GitHub knows counts until it's
/// forgotten, so this may say yes when there's nothing left. What only
/// GitHub holds, such as a queued merge someone else enabled, it can't see.
/// A record or answer that doesn't read says yes, so the pass that reads it
/// says why.
pub fn vacating(root: &Path, repo: &Repo, now: u64) -> bool {
    let records = match persist::records(&persist::dir(root, repo)) {
        Ok(records) => records,
        Err(_) => return true,
    };
    records
        .into_iter()
        .any(|pr| persist::Data::read(root, repo, pr).map_or(true, |record| owes(&record, now)))
}

/// [`vacating`], for one PR's record.
fn owes(record: &super::Record, now: u64) -> bool {
    let submitted = record
        .landing
        .iter()
        .chain(&record.pending)
        .any(|l| l.permission.is_some());
    let unstopped = record.jobs.iter().any(|work| {
        !record.memory.retired_jobs.contains(&work.job.id)
            && match (super::jobs::inspect(work, now), super::jobs::stopped(work)) {
                (Ok(done), Ok(stop)) => done.result.is_none() && stop.is_none(),
                _ => true,
            }
    });
    let deferred = record
        .dispatches
        .iter()
        .any(|d| !d.vacated && d.cancel_asked.is_none());
    !record.live.is_empty() || !record.cleanup.is_empty() || submitted || unstopped || deferred
}

/// An effect a pause, written after its decision, kept from happening. It's
/// neither a failure nor a strike: the next decision reads the pause.
#[derive(Debug)]
pub struct Paused;
impl std::fmt::Display for Paused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the machine or the repository was paused before this effect")
    }
}
impl std::error::Error for Paused {}

/// Refuse an effect on the PR while a pause covers it. Read afresh each
/// time, right before the effect.
pub(crate) fn effect(root: &Path, repo: &Repo, pr: u64) -> Result<()> {
    match read(root, repo)? {
        Some(pause) if pause.covers(pr) => Err(Box::new(Paused)),
        _ => Ok(()),
    }
}

/// Whether a step takes work off rather than puts it on: the only steps a
/// pause lets through. Stopping a deferred run, leaving the train and taking
/// GitHub's queued merge off vacate too.
pub(crate) fn vacates(step: &super::Step) -> bool {
    use super::Step;
    matches!(
        step,
        Step::Wait { .. }
            | Step::Retry { .. }
            | Step::StopJob(_)
            | Step::CancelDeferred(_)
            | Step::LeaveTrain
            | Step::DisableAutoMerge
    )
}

/// Cancel owned unfinished workers independently of the primary intention.
/// Cleanup can replace StopJob with train departure, queued-merge removal or
/// a pending-landing wait. Recovery also calls this for records absent from
/// GitHub's open list, without needing to hydrate or reread their PRs.
/// Finished answers are preserved; cancellation is not a deadline failure.
pub(crate) fn cancel(
    root: &Path,
    repo: &Repo,
    pr: u64,
    record: &mut super::Record,
    held: bool,
) -> Result<bool> {
    let why = if read(root, repo)?.is_some_and(|p| p.covers(pr)) {
        Stop::Paused
    } else if held {
        Stop::Held
    } else {
        return Ok(false);
    };
    let mut changed = false;
    for work in &record.jobs {
        let answer: super::jobs::Completion = persist::load(&work.path.with_extension("answer"))?;
        if answer.result.is_none() {
            super::jobs::cancel(work, why)?;
            changed |= record.memory.stopping.insert(work.job.id.clone());
        }
    }
    Ok(changed)
}

/// Why a worker was asked to stop, as its cancellation marker records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// Its answer could no longer decide anything.
    Obsolete,
    /// Its repository was paused.
    Paused,
    /// Its PR was held.
    Held,
}
impl Stop {
    pub(crate) fn marker(self) -> &'static [u8] {
        match self {
            Self::Obsolete => b"obsolete\n",
            Self::Paused => b"paused\n",
            Self::Held => b"held\n",
        }
    }
    /// The stop a marker records. Any other marker (a deadline's) is no
    /// stop: its worker failed.
    pub(crate) fn from_marker(marker: &[u8]) -> Option<Self> {
        [Self::Obsolete, Self::Paused, Self::Held]
            .into_iter()
            .find(|stop| stop.marker() == marker)
    }
}
