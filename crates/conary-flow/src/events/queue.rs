//! A durable mailbox: the repositories whose passes run, one pass at a time
//! each, and each one's dirty bit, kept in the data directory's `flow.db`
//! ([`super::store`]). Every change reads it whole and writes what changed in
//! one transaction, so `cn flow db` may repair it beside a running worker.
use super::Kick;
pub use super::store::mailbox::Recovery;
use super::store::mailbox::{self, State};
use super::store::{self, Open, WorkerLock};
use crate::flow::{
    Next, Report,
    persist::{self, Result},
};
use rusqlite::{Connection, TransactionBehavior};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// A write-ahead log past this many bytes is moved into the database and
/// truncated as the worker goes idle.
const IDLE_CHECKPOINT: u64 = 1 << 20;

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
/// 64 minutes ([`mailbox::backoff_secs`]).
fn backoff(now: u64, attempts: u32) -> u64 {
    now.saturating_add(mailbox::backoff_secs(attempts))
}

enum MachinePause {
    None,
    Active(crate::flow::Pause),
    Unreadable,
}

/// The worker's connection, and how many changes this process made to the
/// mailbox: under one lock, which the sleeper's condvar waits on.
struct Inner {
    conn: Connection,
    revision: u64,
    last_prune_at: Option<u64>,
    /// [`Queue::close`]d: it takes no change after.
    closed: bool,
}

struct Shared {
    inner: Mutex<Inner>,
    changed: Condvar,
    /// [`Queue::stop`]ped: no pass starts after. Set under `inner`'s lock,
    /// so a sleeping worker sees it or is woken by it.
    stopping: AtomicBool,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }
}

pub struct Queue {
    shared: Arc<Shared>,
    /// The flow's data directory, the passes' root, where the machine's
    /// pause is.
    data: PathBuf,
    _pause_watch: conary_core::watch::FileWatch,
    _lock: WorkerLock,
}
impl Queue {
    pub fn open(data: &Path) -> Result<Self> {
        store::prepare_dir(data, Open::Create)?;
        let lock = WorkerLock::take(data)?;
        // A write in the data directory stopped before its rename (a
        // restart is enough) left its temporary here. Every writer of this
        // directory's temporaries takes this lock (`cn flow
        // export-legacy`), so each is a leftover, whatever its age
        // (Conary#693). Only upkeep: one that can't be swept stays.
        conary_core::leftover::sweep(data, persist::is_temporary, Duration::ZERO);
        // Validate `data/flow` is not a symlink/foreign dir, then arm the
        // machine-pause watch before opening/importing `flow.db` so an
        // unwatched `data/flow` fails closed with its watch error.
        super::store::legacy_flow::check_flow_root(data)?;
        let watcher_slot: Arc<std::sync::OnceLock<Arc<Shared>>> =
            Arc::new(std::sync::OnceLock::new());
        let watcher_target = Arc::clone(&watcher_slot);
        // The machine's pause, and `cn flow db`'s nudge after a repair.
        let pause_watch = conary_core::watch::FileWatch::watch_nested_any(
            data,
            "flow",
            &["machine.pause", store::NUDGE],
            move || {
                if let Some(watcher_shared) = watcher_target.get() {
                    let _inner = watcher_shared
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    watcher_shared.changed.notify_all();
                }
            },
        )
        .map_err(|e| format!("can't watch for the machine's pause: {e}"))?;
        let mut conn = store::connect(data, Open::Create)?;
        // Every pass that was running when the last conaryd stopped runs
        // again.
        mailbox::change::<_, persist::Error>(&mut conn, |s, _| {
            let running = std::mem::take(&mut s.running);
            s.pending.extend(running);
            Ok(())
        })?;
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                conn,
                revision: 0,
                last_prune_at: None,
                closed: false,
            }),
            changed: Condvar::new(),
            stopping: AtomicBool::new(false),
        });
        let _ = watcher_slot.set(Arc::clone(&shared));
        Ok(Self {
            shared,
            data: data.to_owned(),
            _pause_watch: pause_watch,
            _lock: lock,
        })
    }
    #[cfg(test)]
    pub(crate) fn duplicate_lock(&self) -> std::fs::File {
        self._lock.duplicate()
    }
    /// The mailbox as the database holds it now.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> super::store::LegacyMailbox {
        let mut inner = self.shared.lock();
        let state = mailbox::read(&mut inner.conn).unwrap();
        super::store::LegacyMailbox::of(state, mailbox::owned_all(&inner.conn).unwrap())
    }
    /// Changes the mailbox by `f`, which decides from it whole, read and
    /// written back in one `IMMEDIATE` transaction ([`mailbox::change`]),
    /// unless `f` refuses: then nothing is saved or changed. `f` is given
    /// the transaction, for what isn't in [`State`].
    fn try_change<T>(&self, f: impl FnOnce(&mut State, &Connection) -> Result<T>) -> Result<T> {
        self.write(|conn| mailbox::change(conn, f))
    }
    /// Writes to the mailbox by `f`, on the worker's connection under the
    /// state's lock, and wakes a sleeping worker after: the one way every
    /// change is made, whole ([`Self::try_change`]) or one repository's rows
    /// by a statement of their own.
    fn write<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut inner = self.shared.lock();
        self.write_locked(&mut inner, f)
    }
    /// [`Self::write`], its lock already held.
    fn write_locked<T>(
        &self,
        inner: &mut Inner,
        f: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        if inner.closed {
            return Err("the flow's mailbox is closed: conaryd is stopping".into());
        }
        let result = f(&mut inner.conn)?;
        self.changed_locked(inner);
        Ok(result)
    }
    fn changed_locked(&self, inner: &mut Inner) {
        inner.revision = inner.revision.wrapping_add(1);
        self.shared.changed.notify_all();
    }
    /// Another connection of this process changed the mailbox (the
    /// webhook listener's): a sleeping worker looks again.
    pub(crate) fn changed(&self) {
        let mut inner = self.shared.lock();
        self.changed_locked(&mut inner);
    }
    /// Runs automatic 14-day retention pruning (+ expired deliveries/owned
    /// statuses + `PRAGMA incremental_vacuum`) and moves the write-ahead log
    /// into the database and truncates it when grown past [`IDLE_CHECKPOINT`]
    /// or daily on idle. Only upkeep: it fails nothing.
    fn upkeep(&self) {
        self.upkeep_at(crate::flow::jobs::now());
    }
    pub(crate) fn upkeep_at(&self, now: u64) {
        let mut inner = self.shared.lock();
        let prune_due = inner
            .last_prune_at
            .is_none_or(|last| now >= last.saturating_add(3600));
        if prune_due && store::prune_retention(&mut inner.conn, &self.data, now).is_ok() {
            inner.last_prune_at = Some(now);
        }
        let wal_large = store::size(&self.data, "-wal") > IDLE_CHECKPOINT;
        let daily_due = store::daily_checkpoint_due(&inner.conn, now).unwrap_or(false);
        if wal_large || daily_due {
            let _ = store::checkpoint(&inner.conn);
            let _ = store::record_checkpoint(&inner.conn, now);
        }
    }
    /// What the machine's pause lets start now, of the repos `repos` lists,
    /// asked only when it's paused: read afresh, under the state's lock, so
    /// a kick that comes with a resume can't slip between this read and the
    /// sleep it would wake. Never inside a mailbox write's transaction:
    /// telling which repos have work to take off reads each one's records,
    /// and no other writer (the webhook listener, `cn flow db`, a pass's
    /// job) waits on that.
    fn inspect_gate(
        &self,
        repos: impl FnOnce() -> Result<BTreeSet<String>>,
    ) -> Result<(MachinePause, Gate)> {
        Ok(match crate::flow::pause::read_machine(&self.data) {
            Ok(None) => (MachinePause::None, Gate::Open),
            Ok(Some(pause)) => {
                let repos = repos()?;
                #[cfg(test)]
                tests::GATING.with_borrow_mut(|probe| probe.as_mut().map(|p| p()));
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
        })
    }
    /// Sets the repo's dirty bit, one statement on its row
    /// ([`mailbox::kick`]).
    pub fn kick(&self, kick: Kick) -> Result<()> {
        // A pass reads repo-wide occupancy and train state even for one PR.
        // Coalescing to repo scope also handles checks with no PR association.
        self.write(|conn| Ok(mailbox::kick(conn, &kick.repo)?))
    }
    /// Records the running `conaryd`'s configured repositories in `flow.db`'s
    /// `schema_meta` so external `cn flow kick` callers targeting `--data`
    /// refuse unlisted or typoed repositories.
    pub fn set_runtime_repos(&self, repos: &[conary_core::op::Repo]) -> Result<()> {
        let mut inner = self.shared.lock();
        if inner.closed {
            return Err("the flow's mailbox is closed: conaryd is stopping".into());
        }
        store::set_runtime_repos(&mut inner.conn, repos)?;
        Ok(())
    }
    /// A signed status event remains distinct until its repo's running pass
    /// has recorded its response ID. This also handles delivery before HTTP
    /// reply. One statement on its row ([`mailbox::status`]).
    pub fn status(&self, repo: &str, id: u64) -> Result<()> {
        self.write(|conn| Ok(mailbox::status(conn, repo, id)?))
    }
    /// Records that the flow posted `repo`'s status `id` at `now`: its
    /// event is its own echo for a day ([`mailbox::own`]). Its rows alone,
    /// in a transaction of their own: every status the flow posts records
    /// one, and none needs the mailbox read.
    pub fn own_status(&self, repo: &str, id: u64, now: u64) -> Result<()> {
        self.write(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            mailbox::own(&tx, repo, id, now)?;
            tx.commit()?;
            Ok(())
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
    /// status events, bookings and recovery, as a held repo does. Once
    /// [`Self::stop`]ped, it takes none.
    ///
    /// The pause is read, and which repos have work to take off told,
    /// before the mailbox's write transaction begins, under the state's lock
    /// all the same ([`Self::inspect_gate`]). A repo another connection
    /// wrote in between wasn't looked at: it's held for this take, and a
    /// new pause isn't recorded as acted on until a take has seen every
    /// repo, so the next take, which that write wakes, starts it if it may.
    pub fn take(&self, now: u64) -> Result<Option<Work>> {
        let mut inner = self.shared.lock();
        // Under the state's lock, as `stop` sets it: a pass taken before it
        // is one the stop lets end.
        if self.shared.stopping.load(Ordering::SeqCst) {
            return self.write_locked(&mut inner, |_| Ok(None));
        }
        let mut seen = None;
        let (pause, gate) = self.inspect_gate(|| {
            let repos = mailbox::read(&mut inner.conn)?.all_repos();
            seen = Some(repos.clone());
            Ok(repos)
        })?;
        self.write_locked(&mut inner, |conn| {
            mailbox::change(conn, |s, conn| take(s, conn, now, pause, &gate, seen))
        })
    }
    pub fn finish(&self, work: &Work, reports: &[Report], now: u64) -> Result<()> {
        self.try_change(|s, _| {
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
        let until = limit.map(|seconds| now.saturating_add(seconds));
        self.write(|conn| {
            mailbox::fail(conn, &work.repo, now, until)?
                .ok_or_else(|| format!("{} wasn't running", work.repo).into())
        })
    }
    /// Until when GitHub's rate limit holds every repository, if it does
    /// at `now`: its one row read ([`mailbox::limited`]).
    pub fn limited(&self, now: u64) -> Result<Option<u64>> {
        let inner = self.shared.lock();
        Ok(mailbox::limited(&inner.conn)?.filter(|until| *until > now))
    }
    /// A repo's booked recovery, if its last pass failed: its one row read
    /// ([`mailbox::recovery`]).
    pub fn recovery(&self, repo: &str) -> Result<Option<Recovery>> {
        let inner = self.shared.lock();
        Ok(mailbox::recovery(&inner.conn, &repo.to_lowercase())?)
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
    /// Runs every pass as it comes due, until [`Self::stop`]: then it
    /// starts no more, and returns once the passes running end, their
    /// bookings made. A failed pass is booked, never fatal. Each repo's
    /// pass runs on a thread of its own as soon as it's due, whatever other
    /// repos' passes are doing, and a repo's next pass waits for its last.
    /// `failed` hears of each failed pass, for the log. A mailbox that
    /// can't be written, or a panic past a pass, stops the worker with its
    /// error once the passes running end, stopped or not.
    pub fn work(
        &self,
        pass: impl Fn(&Work) -> Result<Vec<Report>> + Sync,
        failed: impl Fn(&str, Recovery) + Sync,
    ) -> Result<()> {
        let broken: Mutex<Option<persist::Error>> = Mutex::new(None);
        let (pass, failed, broken) = (&pass, &failed, &broken);
        std::thread::scope(|scope| {
            loop {
                if let Some(e) = broken.lock().unwrap().take() {
                    return Err(e);
                }
                if self.shared.stopping.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let started = crate::flow::jobs::now();
                let Some(work) = self.take(started)? else {
                    self.upkeep();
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
                        let _inner = self.shared.lock();
                        self.shared.changed.notify_all();
                    }
                });
            }
        })?;
        // A pass that broke the mailbox as the worker stopped.
        match broken.lock().unwrap().take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
    /// Asks [`Self::work`] to stop: no pass starts after this, and it
    /// returns once those running have ended. Kicks, status events and the
    /// passes' own bookings are still taken meanwhile.
    pub fn stop(&self) {
        let _inner = self.shared.lock();
        self.shared.stopping.store(true, Ordering::SeqCst);
        self.shared.changed.notify_all();
    }
    /// Moves the write-ahead log into the database and truncates it, as
    /// dropping the queue does, and takes no change after: conaryd's last
    /// word on its mailbox as it stops, once its worker and its webhook
    /// listener have. A flow worker's exit heard after this kicks nothing;
    /// the next conaryd kicks every repository as it starts
    /// ([`super::Runtime::restart`]). `Err` when the log isn't moved whole:
    /// another connection (`cn flow db`, a flow worker) is reading or
    /// writing it, and what it holds is read at the next open.
    pub fn close(&self) -> Result<()> {
        // As in `drop`: a poisoned lock still closes.
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.closed = true;
        let (busy, log, moved) = store::checkpoint(&inner.conn)?;
        if busy || moved < log {
            return Err(format!(
                "{moved} of its write-ahead log's {log} frames moved: another connection holds it"
            )
            .into());
        }
        Ok(())
    }
    /// Wait only for a message or a booked deadline. There is no polling clock.
    pub fn wait(&self) {
        self.sleep(|| false);
    }
    /// [`Self::wait`], or not at all once `stop` says so. `stop` is asked
    /// under the state's lock.
    fn sleep(&self, stop: impl Fn() -> bool) {
        let mut inner = self.shared.lock();
        let initial_revision = inner.revision;
        loop {
            if stop()
                || self.shared.stopping.load(Ordering::SeqCst)
                || inner.revision != initial_revision
            {
                return;
            }
            // Read afresh at each look: `cn flow db` may have changed it.
            // One that doesn't read wakes the worker, whose take meets it.
            let Ok(state) = mailbox::read(&mut inner.conn) else {
                return;
            };
            let all = state.all_repos();
            let Ok((pause, gate)) = self.inspect_gate(|| Ok(all.clone())) else {
                return;
            };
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
                        .wait_timeout(inner, Duration::from_secs(at.saturating_sub(now)))
                        .unwrap();
                    inner = next;
                    if waited.timed_out() {
                        return;
                    }
                }
                None => {
                    inner = self.shared.changed.wait(inner).unwrap();
                }
            }
        }
    }
}
impl Drop for Queue {
    /// Dropped, it moves the write-ahead log into the database and
    /// truncates it. Only upkeep: it fails nothing. conaryd stopped by
    /// SIGTERM or SIGINT [`Queue::close`]s and drops it; one killed outright
    /// leaves what it committed in the log, read at the next open.
    fn drop(&mut self) {
        let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        _ = store::checkpoint(&inner.conn);
    }
}
/// A take's change of the mailbox `s`, by the machine's `pause` and the
/// `gate` it makes, told of the repos `seen` (when it's paused) before the
/// transaction `conn` began.
fn take(
    s: &mut State,
    conn: &Connection,
    now: u64,
    pause: MachinePause,
    gate: &Gate,
    seen: Option<BTreeSet<String>>,
) -> Result<Option<Work>> {
    match pause {
        MachinePause::None => s.machine_pause = None,
        MachinePause::Active(p) => {
            if s.machine_pause.as_ref() != Some(&p) {
                let all = s.all_repos();
                // A repo written since the gate looked is held by it, and
                // gets its promotion at the next take, which sees it.
                if seen.is_some_and(|seen| all.is_subset(&seen)) {
                    s.machine_pause = Some(p);
                }
                for repo in all {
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
    let held = s.held(now, gate);
    for (repo, ids) in std::mem::take(&mut s.status_events) {
        if s.running.contains(&repo) {
            s.status_events.insert(repo, ids); // Its response IDs are still coming.
            continue;
        }
        let mut echoes = true;
        for id in &ids {
            echoes &= mailbox::owned(conn, &repo, *id)?;
        }
        if !echoes {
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
    let Some(repo) = s.pending.iter().find(|r| s.may_start(r, &held)).cloned() else {
        return Ok(None);
    };
    s.pending.remove(&repo);
    s.running.insert(repo.clone());
    Ok(Some(Work { repo }))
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

#[cfg(test)]
mod tests;
