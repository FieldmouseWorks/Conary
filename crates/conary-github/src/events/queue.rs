//! A durable mailbox: the repositories whose passes run, one pass at a time
//! each, and each one's dirty bit.
use super::Kick;
use crate::flow::{
    Next, Report,
    persist::{self, Result},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct State {
    pending: BTreeSet<String>,
    // The repositories whose passes are running, one pass each. An earlier
    // conaryd's `active`, the one it ran, is read as no field, and the
    // `running` written here is no field to it: either one, starting, kicks
    // every repository it lists.
    #[serde(default)]
    running: BTreeSet<String>,
    #[serde(default)]
    status_events: BTreeMap<String, BTreeSet<u64>>,
    #[serde(default)]
    owned_statuses: BTreeMap<String, BTreeMap<u64, u64>>,
    #[serde(default)]
    failures: BTreeMap<String, BTreeMap<u64, u32>>,
    // One home for a PR's next unconsumed booking, replaced by each pass.
    waits: BTreeMap<String, BTreeMap<u64, u64>>,
    // A repo whose whole pass failed, until a pass of it finishes.
    #[serde(default)]
    recovery: BTreeMap<String, Recovery>,
    // Until when GitHub's rate limit, met by a pass, holds every repository:
    // all of them ask GitHub with one token command's tokens, and every
    // pass also asks the anchor's repository.
    #[serde(default)]
    limited: Option<u64>,
    // Last machine pause acted on by a take, so a newly written machine pause
    // promotes every vacating (or running) repo once to drain it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    machine_pause: Option<crate::flow::Pause>,
    #[serde(skip)]
    revision: u64,
}
/// What the machine's pause lets start, read from the flow's data
/// directory at each look at the mailbox.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Gate {
    /// No machine pause: every repo may.
    Open,
    /// The machine is paused, or its pause doesn't read: only these repos,
    /// which have work to take off ([`crate::flow::pause::vacating`]), may. None may when
    /// the pause doesn't read, since no pass could tell what to stop.
    Vacating(BTreeSet<String>),
}
impl Gate {
    /// Whether the machine's pause holds `repo`: its kicks stay pending and
    /// its bookings and recovery booked, waking nothing, until a pass of it
    /// may start again.
    fn holds(&self, repo: &str) -> bool {
        match self {
            Self::Open => false,
            Self::Vacating(repos) => !repos.contains(repo),
        }
    }
}
/// Which repos may not start a pass now.
struct Held<'a> {
    /// GitHub's rate limit holds every one of them.
    all: bool,
    /// Those whose failed pass holds them until their recovery time.
    these: BTreeSet<String>,
    gate: &'a Gate,
}
impl Held<'_> {
    fn contains(&self, repo: &str) -> bool {
        self.all || self.these.contains(repo) || self.gate.holds(repo)
    }
}
impl State {
    /// Repos held, kicks and bookings alike: every one while GitHub's rate
    /// limit holds them, those whose failed pass holds them until their
    /// recovery time, and those the machine's pause holds.
    fn held<'a>(&self, now: u64, gate: &'a Gate) -> Held<'a> {
        Held {
            all: self.limited.is_some_and(|until| until > now),
            these: self
                .recovery
                .iter()
                .filter(|(_, r)| r.at > now)
                .map(|(repo, _)| repo.clone())
                .collect(),
            gate,
        }
    }
    /// Every repo the mailbox has anything of.
    fn repos(&self) -> BTreeSet<String> {
        self.pending
            .iter()
            .chain(self.status_events.keys())
            .chain(self.waits.keys())
            .chain(self.recovery.keys())
            .cloned()
            .collect()
    }
    /// Every repo the mailbox knows of, including any with an active pass.
    fn all_repos(&self) -> BTreeSet<String> {
        let mut repos = self.repos();
        repos.extend(self.running.iter().cloned());
        repos
    }
    /// Whether a pending repo may start now: not held, and no pass of it
    /// running.
    fn may_start(&self, repo: &str, held: &Held<'_>) -> bool {
        !held.contains(repo) && !self.running.contains(repo)
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct Work {
    pub repo: String,
}
/// A repository's booked retry after its whole pass failed: when it runs
/// again, and how many of its passes in a row have failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recovery {
    pub at: u64,
    pub attempts: u32,
}
/// What [`Queue::run_one`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Ran {
    /// Nothing was due.
    Idle,
    /// A pass ran and its reports were booked.
    Finished,
    /// A whole pass failed, and its repository's recovery is booked.
    Failed { repo: String, recovery: Recovery },
}
/// The retry after `attempts` failures in a row: 60 seconds, doubling up to
/// 64 minutes.
fn backoff(now: u64, attempts: u32) -> u64 {
    now.saturating_add(60 * (1u64 << attempts.min(6)))
}

enum MachinePause {
    None,
    Active(crate::flow::Pause),
    Unreadable,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

pub struct Queue {
    shared: Arc<Shared>,
    path: PathBuf,
    /// The flow's data directory, the passes' root, where the machine's
    /// pause is.
    data: PathBuf,
    _pause_watch: Option<conary_core::watch::FileWatch>,
    _lock: persist::LocalLock,
}
impl Queue {
    pub fn open(data: &Path) -> Result<Self> {
        std::fs::create_dir_all(data)?;
        let lock = persist::LocalLock::take(&data.join("events.lock"))?;
        // A write of the mailbox or the delivery record stopped before its
        // rename (a restart is enough) left its temporary here. Every writer
        // of this directory is this process's, under this lock, so each is a
        // leftover, whatever its age (Conary#693). Only upkeep: one that
        // can't be swept stays.
        conary_core::leftover::sweep(data, persist::is_temporary, Duration::ZERO);
        let path = data.join("events.json");
        let mut state: State = persist::load(&path)?;
        // Every pass that was running when the last conaryd stopped runs
        // again.
        let running = std::mem::take(&mut state.running);
        state.pending.extend(running);
        persist::save(&path, &state)?;
        let shared = Arc::new(Shared {
            state: Mutex::new(state),
            changed: Condvar::new(),
        });
        let watcher_shared = Arc::clone(&shared);
        let pause_watch = match conary_core::watch::FileWatch::watch_nested(
            data,
            "flow",
            "machine.pause",
            move || {
                let _state = watcher_shared
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                watcher_shared.changed.notify_all();
            },
        ) {
            Ok(watch) => Some(watch),
            Err(e) => {
                eprintln!("conaryd: can't watch for the machine's pause: {e}");
                None
            }
        };
        Ok(Self {
            shared,
            path,
            data: data.to_owned(),
            _pause_watch: pause_watch,
            _lock: lock,
        })
    }
    #[cfg(test)]
    pub(crate) fn duplicate_lock(&self) -> std::fs::File {
        self._lock.duplicate()
    }
    fn change<T>(&self, f: impl FnOnce(&mut State) -> T) -> Result<T> {
        self.try_change(|s| Ok(f(s)))
    }
    /// [`Self::change`], unless `f` refuses: then nothing is saved or
    /// changed.
    fn try_change<T>(&self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let mut state = self.shared.state.lock().unwrap();
        let mut next = state.clone();
        let result = f(&mut next)?;
        next.revision = state.revision.wrapping_add(1);
        persist::save(&self.path, &next)?;
        *state = next;
        self.shared.changed.notify_all();
        Ok(result)
    }
    /// What the machine's pause lets start now, of `repos`: read afresh,
    /// under the state's lock, so a kick that comes with a resume can't
    /// slip between this read and the sleep it would wake.
    fn inspect_gate(&self, repos: BTreeSet<String>) -> (MachinePause, Gate) {
        match crate::flow::pause::read_machine(&self.data) {
            Ok(None) => (MachinePause::None, Gate::Open),
            Ok(Some(pause)) => {
                let now = crate::flow::jobs::now();
                let data = &self.data;
                let vacating = repos
                    .into_iter()
                    .filter(|repo| {
                        // Under the state's lock: a panic reading its
                        // records would poison it, so it's work to take
                        // off, for its pass to meet.
                        std::panic::catch_unwind(|| {
                            repo.parse::<conary_core::op::Repo>()
                                .map_or(true, |parsed| {
                                    crate::flow::pause::vacating(data, &parsed, now)
                                })
                        })
                        .unwrap_or(true)
                    })
                    .collect();
                (MachinePause::Active(pause), Gate::Vacating(vacating))
            }
            Err(_) => {
                // Not its text: no pass starts until it reads. Under the
                // state's lock, so a log that can't be written panics nothing.
                let _ = std::io::Write::write_all(
                    &mut std::io::stderr(),
                    b"conaryd: the machine's pause doesn't read; no flow pass starts until it does\n",
                );
                (MachinePause::Unreadable, Gate::Vacating(BTreeSet::new()))
            }
        }
    }
    pub fn kick(&self, kick: Kick) -> Result<()> {
        // A pass reads repo-wide occupancy and train state even for one PR.
        // Coalescing to repo scope also handles checks with no PR association.
        self.change(|s| {
            s.pending.insert(kick.repo.to_lowercase());
        })
    }
    /// A signed status event remains distinct until its repo's running pass
    /// has recorded its response ID. This also handles delivery before HTTP reply.
    pub fn status(&self, repo: &str, id: u64) -> Result<()> {
        self.change(|s| {
            s.status_events
                .entry(repo.to_lowercase())
                .or_default()
                .insert(id);
        })
    }
    pub fn own_status(&self, repo: &str, id: u64, now: u64) -> Result<()> {
        self.change(|s| {
            let owned = s.owned_statuses.entry(repo.to_lowercase()).or_default();
            owned.retain(|_, at| now < at.saturating_add(86400));
            owned.insert(id, now);
        })
    }
    /// Nonblocking form, also used by deterministic clock tests. It takes
    /// a pending repo with no pass running, while other repos' passes run.
    /// A running repo's status events, due bookings and recovery stay as
    /// they are until its pass ends, as they did while one pass ran at a
    /// time; its kicks set its dirty bit, and it runs again after.
    ///
    /// While the machine is paused, only a repo with work to take off may
    /// start ([`crate::flow::pause::vacating`]); the rest keep their kicks,
    /// status events, bookings and recovery, as a held repo does.
    pub fn take(&self, now: u64) -> Result<Option<Work>> {
        self.change(|s| {
            let (pause, gate) = self.inspect_gate(s.all_repos());
            match pause {
                MachinePause::None => s.machine_pause = None,
                MachinePause::Active(p) => {
                    if s.machine_pause.as_ref() != Some(&p) {
                        s.machine_pause = Some(p);
                        for repo in s.all_repos() {
                            if !gate.holds(&repo) || s.running.contains(&repo) {
                                if !gate.holds(&repo)
                                    && !s.running.contains(&repo)
                                    && let Some(recovery) = s.recovery.get_mut(&repo)
                                {
                                    // Let the first vacating pass for this pause bypass
                                    // an earlier failure's backoff; keep `attempts` so a
                                    // new failure during the pause still backs off.
                                    recovery.at = recovery.at.min(now);
                                }
                                s.pending.insert(repo);
                            }
                        }
                    }
                }
                MachinePause::Unreadable => {}
            }
            let held = s.held(now, &gate);
            for (repo, ids) in std::mem::take(&mut s.status_events) {
                if s.running.contains(&repo) {
                    s.status_events.insert(repo, ids); // Its response IDs are still coming.
                    continue;
                }
                let owned = s.owned_statuses.get(&repo);
                if ids
                    .iter()
                    .any(|id| owned.is_none_or(|owned| !owned.contains_key(id)))
                {
                    s.pending.insert(repo);
                }
            }
            for (repo, waits) in &mut s.waits {
                if held.contains(repo) || s.running.contains(repo) {
                    continue; // Its bookings stay booked until it may run.
                }
                let before = waits.len();
                waits.retain(|_, at| *at > now);
                if waits.len() != before {
                    s.pending.insert(repo.clone());
                }
            }
            for (repo, recovery) in &s.recovery {
                if recovery.at <= now && !s.running.contains(repo) {
                    s.pending.insert(repo.clone());
                }
            }
            let repo = s.pending.iter().find(|r| s.may_start(r, &held)).cloned()?;
            s.pending.remove(&repo);
            s.running.insert(repo.clone());
            Some(Work { repo })
        })
    }
    pub fn finish(&self, work: &Work, reports: &[Report], now: u64) -> Result<()> {
        self.try_change(|s| {
            ran(s, work)?;
            s.recovery.remove(&work.repo);
            let waits = s.waits.entry(work.repo.clone()).or_default();
            waits.clear(); // A repo pass reports every open PR; closed PRs lose bookings.
            let failures = s.failures.entry(work.repo.clone()).or_default();
            failures.retain(|pr, _| reports.iter().any(|r| r.pr == *pr && r.error.is_some()));
            for report in reports {
                if report.error.is_some() {
                    let attempts = failures.entry(report.pr).or_default();
                    let retry = backoff(now, *attempts);
                    *attempts = attempts.saturating_add(1);
                    waits.insert(report.pr, retry);
                }
                if let Some(at) = report.next.as_ref().and_then(|n| booking(n, now)) {
                    waits
                        .entry(report.pr)
                        .and_modify(|old| *old = (*old).min(at))
                        .or_insert(at);
                }
            }
            // Pending was populated independently while active; never clear it.
            Ok(())
        })
    }
    /// Books a recovery for a repo whose whole pass failed, before any
    /// report, its backoff counted from `now`: the time the pass failed. Its PR bookings stay as the last finished pass left them, and
    /// kicks queued meanwhile stay queued; both wait for the recovery.
    ///
    /// A pass that met GitHub's rate limit, GitHub asking to be left alone
    /// `limit` seconds ([`crate::api::ApiError::retry_after`]), holds every
    /// repository until then, a later hold already booked kept, and its own
    /// recovery is the later of its backoff and that time: every limit
    /// carries a wait, a minute when GitHub names none. A failure with no
    /// `limit` holds its own repository by its backoff alone.
    pub fn fail(&self, work: &Work, now: u64, limit: Option<u64>) -> Result<Recovery> {
        self.try_change(|s| {
            ran(s, work)?;
            let until = limit.map(|seconds| now.saturating_add(seconds));
            if let Some(until) = until {
                s.limited = Some(s.limited.map_or(until, |held| held.max(until)));
            }
            let recovery = s.recovery.entry(work.repo.clone()).or_insert(Recovery {
                at: now,
                attempts: 0,
            });
            recovery.at = backoff(now, recovery.attempts).max(until.unwrap_or(0));
            recovery.attempts = recovery.attempts.saturating_add(1);
            Ok(*recovery)
        })
    }
    /// Until when GitHub's rate limit holds every repository, if it does
    /// at `now`.
    pub fn limited(&self, now: u64) -> Option<u64> {
        self.shared
            .state
            .lock()
            .unwrap()
            .limited
            .filter(|until| *until > now)
    }
    /// A repo's booked recovery, if its last pass failed.
    pub fn recovery(&self, repo: &str) -> Option<Recovery> {
        self.shared
            .state
            .lock()
            .unwrap()
            .recovery
            .get(repo)
            .copied()
    }
    /// Dispatch one mailbox entry through the supplied shared pass entry.
    /// A failed pass books its repo's recovery; only the mailbox's own
    /// errors are returned. `clock` is read before the pass, to take its
    /// work and judge which of its bookings it already saw, and again after
    /// a failed one, so its whole backoff starts once the pass has given up,
    /// however long its requests took.
    pub fn run_one(
        &self,
        clock: impl Fn() -> u64,
        pass: impl FnOnce(&Work) -> Result<Vec<Report>>,
    ) -> Result<Ran> {
        let started = clock();
        let Some(work) = self.take(started)? else {
            return Ok(Ran::Idle);
        };
        self.settle(work, started, clock, pass)
    }
    /// Runs `work`'s pass, taken at `started`, and books what it came to. A
    /// pass that panics failed, as one that returns an error does: its repo
    /// is booked for recovery, never left running with no pass.
    fn settle(
        &self,
        work: Work,
        started: u64,
        clock: impl Fn() -> u64,
        pass: impl FnOnce(&Work) -> Result<Vec<Report>>,
    ) -> Result<Ran> {
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pass(&work)))
            .unwrap_or_else(|_| Err(Box::new(Panicked) as persist::Error));
        match ran {
            Ok(reports) => {
                self.finish(&work, &reports, started)?;
                Ok(Ran::Finished)
            }
            Err(e) => {
                let limit = crate::api::limit(&*e).and_then(crate::api::ApiError::retry_after);
                let recovery = self.fail(&work, clock(), limit)?;
                Ok(Ran::Failed {
                    repo: work.repo,
                    recovery,
                })
            }
        }
    }
    /// Runs every pass as it comes due, for as long as the mailbox can be
    /// written: a failed pass is booked, never fatal. Each repo's pass runs
    /// on a thread of its own as soon as it's due, whatever other repos'
    /// passes are doing, and a repo's next pass waits for its last.
    /// `failed` hears of each failed pass, for the log. A mailbox that
    /// can't be written, or a panic past a pass, stops the worker once the
    /// passes running end.
    pub fn work(
        &self,
        pass: impl Fn(&Work) -> Result<Vec<Report>> + Sync,
        failed: impl Fn(&str, Recovery) + Sync,
    ) -> Result<std::convert::Infallible> {
        let broken: Mutex<Option<persist::Error>> = Mutex::new(None);
        let (pass, failed, broken) = (&pass, &failed, &broken);
        std::thread::scope(|scope| {
            loop {
                if let Some(e) = broken.lock().unwrap().take() {
                    return Err(e);
                }
                let started = crate::flow::jobs::now();
                let Some(work) = self.take(started)? else {
                    self.sleep(|| broken.lock().unwrap().is_some());
                    continue;
                };
                scope.spawn(move || {
                    // A panic past the pass (its booking, or `failed`
                    // writing the log) stops the worker as a broken
                    // mailbox does, rather than ending this thread alone.
                    let settled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        match self.settle(work, started, crate::flow::jobs::now, pass)? {
                            Ran::Failed { repo, recovery } => failed(&repo, recovery),
                            Ran::Idle | Ran::Finished => {}
                        }
                        Ok(())
                    }))
                    .unwrap_or_else(|_| Err(Box::new(Panicked) as persist::Error));
                    if let Err(e) = settled {
                        *broken.lock().unwrap() = Some(e);
                        // Under the state's lock, so the sleeper either
                        // sees it or is already waiting to be woken.
                        let _state = self.shared.state.lock().unwrap();
                        self.shared.changed.notify_all();
                    }
                });
            }
        })
    }
    /// Wait only for a message or a booked deadline. There is no polling clock.
    pub fn wait(&self) {
        self.sleep(|| false);
    }
    /// [`Self::wait`], or not at all once `stop` says so. `stop` is asked
    /// under the state's lock.
    fn sleep(&self, stop: impl Fn() -> bool) {
        let mut state = self.shared.state.lock().unwrap();
        let initial_revision = state.revision;
        loop {
            if stop() || state.revision != initial_revision {
                return;
            }
            let all = state.all_repos();
            let (pause, gate) = self.inspect_gate(all.clone());
            let new_pause_needs_pass = matches!(
                pause,
                MachinePause::Active(ref p) if state.machine_pause.as_ref() != Some(p)
            ) && all
                .iter()
                .any(|r| !gate.holds(r) || state.running.contains(r));
            if new_pause_needs_pass {
                return;
            }
            let now = crate::flow::jobs::now();
            let held = state.held(now, &gate);
            // A running repo's kicks, status events, bookings and recovery wake
            // nothing before its pass ends, which wakes the sleeper itself.
            if state.pending.iter().any(|r| state.may_start(r, &held))
                || state
                    .status_events
                    .keys()
                    .any(|r| !state.running.contains(r))
            {
                return;
            }
            // A held repo's own bookings wake nothing before its recovery does,
            // a repo the machine's pause holds wakes nothing at all, and nothing
            // wakes before GitHub's rate limit lets go of them all.
            let limited = state.limited.filter(|until| *until > now);
            let soonest = state
                .waits
                .iter()
                .filter(|(repo, _)| state.may_start(repo, &held))
                .flat_map(|(_, w)| w.values().copied())
                .chain(
                    state
                        .recovery
                        .iter()
                        .filter(|(repo, _)| !state.running.contains(*repo) && !gate.holds(repo))
                        .map(|(_, r)| r.at),
                )
                .chain(limited)
                .min()
                .map(|at| limited.map_or(at, |until| at.max(until)));
            match soonest {
                Some(at) if at <= now => return,
                Some(at) => {
                    let (next, waited) = self
                        .shared
                        .changed
                        .wait_timeout(state, Duration::from_secs(at.saturating_sub(now)))
                        .unwrap();
                    state = next;
                    if waited.timed_out() {
                        return;
                    }
                }
                None => {
                    state = self.shared.changed.wait(state).unwrap();
                }
            }
        }
    }
}
/// Marks `work`'s pass as ended: an error, saving nothing, if it wasn't
/// running, which only a bug in the mailbox's own bookkeeping could make.
fn ran(s: &mut State, work: &Work) -> Result<()> {
    if s.running.remove(&work.repo) {
        Ok(())
    } else {
        Err(format!("{} wasn't running", work.repo).into())
    }
}
/// A pass that panicked: its repository is booked for recovery as for any
/// failed pass. The panic's own message is in the log already, written as
/// it happened.
#[derive(Debug)]
pub struct Panicked;
impl std::fmt::Display for Panicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the flow pass panicked")
    }
}
impl std::error::Error for Panicked {}
fn booking(next: &Next, now: u64) -> Option<u64> {
    // Already-consumed overdue deadlines must not form an immediate busy loop.
    next.wait_until
        .into_iter()
        .chain(next.overdue_at)
        .filter(|at| *at > now)
        .min()
}
