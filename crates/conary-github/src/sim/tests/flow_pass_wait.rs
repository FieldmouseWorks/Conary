//! GitHub changes while a pass waits for the ledger's lock, which another
//! writer holds: whatever the pass saw before the wait permits nothing after
//! it. The other writer records nothing, so only GitHub can tell.
//!
//! The change is made exactly when the pass is blocked, as the syscall
//! `/proc` shows its thread in says, so before anything the pass does next.
use super::flow_pass_case::{Case, REPO};
use crate::flow::{SETTLED, jobs};
use crate::sim::{Call, Hub, unblocked};
use conary_core::log;
use conary_core::op::Body;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;

const GATE: &str = "fresh / check";

/// What the pass does once it's permitted.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Effect {
    Merge,
    Join,
    /// The step at the pass's end, landing a green candidate.
    Step,
}
const EFFECTS: [Effect; 3] = [Effect::Merge, Effect::Join, Effect::Step];

/// What changes on GitHub while the pass waits.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Change {
    R2,
    Hold,
    ChangesRequested,
    Thread,
    BaseMoved,
    EvidenceGone,
    /// The settled status, withdrawn by someone else.
    Withdrawn,
    /// The PR can't be read any more.
    Unreadable,
    /// The repository, paused.
    RepoPaused,
    /// The machine, paused.
    MachinePaused,
}

impl Change {
    /// Made on `hub`, or in the flow's data directory `root`.
    fn make(self, hub: &Hub, root: &Path) {
        let paused = |scope| crate::flow::Pause {
            scope,
            reason: "paused as the pass waited".into(),
            at: 0,
        };
        let head = super::head(3);
        match self {
            Self::R2 => hub.label(REPO, 3, &[conary_core::policy::R2_LABEL]),
            Self::Hold => hub.label(REPO, 3, &[&crate::sim::settings().hold_label]),
            Self::ChangesRequested => hub.request_changes(REPO, 3, "maintainer"),
            Self::Thread => hub.flow_thread_at(
                REPO,
                3,
                "PRRT_waited",
                ("src/lib.rs", 1),
                ("maintainer", "P1: this loses data"),
            ),
            Self::BaseMoved => {
                let tip = "e".repeat(40);
                hub.put_commit(&tip, &[super::TRUNK], true);
                hub.set_branch(REPO, "main", &tip);
            }
            Self::EvidenceGone => hub.forget_artifacts(None),
            Self::Withdrawn => hub.post_status(
                &head,
                json!({"context":SETTLED, "state":"pending", "created_at":hub.now(),
                    "description":"withdrawn", "creator":{"login":crate::sim::STEWARD, "id": crate::sim::id(crate::sim::STEWARD),"type":"Bot"}}),
            ),
            Self::Unreadable => hub.fail(Call::FlowSnapshot),
            Self::RepoPaused => crate::flow::pause::pause(
                root,
                &REPO.parse().unwrap(),
                &paused(crate::flow::Scope::Repository),
            )
            .unwrap(),
            Self::MachinePaused => {
                crate::flow::pause::pause_machine(root, &paused(crate::flow::Scope::Machine))
                    .unwrap();
            }
        }
    }
    fn pauses(self) -> bool {
        matches!(self, Self::RepoPaused | Self::MachinePaused)
    }
}

/// A case whose next pass makes `effect`, and its ledger's directory.
fn ready(effect: Effect) -> (Case, PathBuf) {
    let mut c = Case::new();
    c.clean_review();
    if effect != Effect::Merge {
        c.config.settings.train = true;
        c.config.evidence.as_mut().unwrap().require = vec![GATE.into()];
    }
    if effect == Effect::Step {
        c.pass(jobs::now(), false);
        let commit = {
            let store = c.store.borrow();
            let ledger = store.ledger();
            let train = ledger.train(&REPO.parse().unwrap()).unwrap();
            let id = train.in_flight().expect("the first pass built a candidate");
            ledger.candidate(id).unwrap().commit.to_string()
        };
        c.hub.ci(&commit, &[(GATE, "success")]);
        for run in c.hub.checks_on(&commit) {
            c.hub.forget_artifacts(Some(run.id));
            c.attest_run(&commit, run.id, None);
        }
    }
    let dir = c.store.borrow().dir().to_owned();
    (c, dir)
}

fn ops(dir: &Path) -> Vec<conary_core::op::Op> {
    let key = ed25519_dalek::SigningKey::from_bytes(&[5; 32]).verifying_key();
    log::read(dir, &key, None).unwrap()
}

/// Whether `effect` is made.
fn done(effect: Effect, hub: &Hub, dir: &Path) -> bool {
    match effect {
        Effect::Merge | Effect::Step => hub.count(Call::Land) > 0,
        Effect::Join => ops(dir)
            .iter()
            .any(|o| matches!(o.op.body, Body::Join { .. })),
    }
}

/// How often PR 3's head was given a settled success.
fn settled(hub: &Hub) -> usize {
    hub.statuses_json(&super::head(3))
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["context"] == SETTLED && s["state"] == "success")
        .count()
}

/// `flock`'s number among the syscalls.
#[cfg(target_arch = "x86_64")]
const FLOCK: &str = "73";
#[cfg(target_arch = "aarch64")]
const FLOCK: &str = "32";

/// Whether a thread of this process waits for the lock at `path`: in
/// `flock`, asked for it exclusive (`LOCK_EX`), on a descriptor of that very
/// file. The ledger's writer waits on a thread of its own
/// (`conary_core::log`), so any thread's wait is looked at, and only one on
/// this file counts.
fn awaited(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(lock), Ok(tasks)) = (
        std::fs::metadata(path),
        std::fs::read_dir("/proc/self/task"),
    ) else {
        return false;
    };
    tasks.flatten().any(|task| {
        std::fs::read_to_string(task.path().join("syscall")).is_ok_and(|said| {
            let mut said = said.split_whitespace();
            let (call, fd, how) = (said.next(), said.next(), said.next());
            call == Some(FLOCK)
                && how == Some("0x2")
                && fd
                    .and_then(|fd| u64::from_str_radix(fd.trim_start_matches("0x"), 16).ok())
                    .and_then(|fd| std::fs::metadata(format!("/proc/self/fd/{fd}")).ok())
                    .is_some_and(|file| file.dev() == lock.dev() && file.ino() == lock.ino())
        })
    })
}

fn open_lock(path: &Path) -> std::fs::File {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .unwrap()
}

/// The calls of a pass left alone at which another holder could take `lock`
/// and the effect isn't made yet.
fn free_on(effect: Effect, lock_of: impl Fn(&Path) -> PathBuf) -> Vec<usize> {
    let (c, dir) = ready(effect);
    let lock_path = lock_of(&dir);
    let free: Rc<RefCell<Vec<usize>>> = Rc::default();
    let (seen, at, calls) = (Rc::clone(&free), dir.clone(), Cell::new(0));
    c.hub.watch(move |hub| {
        let call = calls.replace(calls.get() + 1);
        let lock = open_lock(&lock_path);
        if lock.try_lock().is_ok() {
            if !done(effect, hub, &at) {
                seen.borrow_mut().push(call);
            }
            // Now, not when a child another test forks closes its copy.
            let _ = lock.unlock();
        }
    });
    c.pass(jobs::now(), false);
    assert!(done(effect, &c.hub, &dir), "{effect:?}, left alone");
    free.take()
}

fn free(effect: Effect) -> Vec<usize> {
    free_on(effect, |dir| dir.join("lock"))
}

/// What a pass did after `change` was made as it waited.
#[derive(Debug)]
struct Waited {
    /// The call the pass made first after its wait, the change made just before it.
    after: usize,
    /// Whether the effect was made after the change.
    acted: bool,
    /// Whether a settled success was written after it.
    granted: bool,
    error: Option<String>,
    /// PR 3's settled state at the pass's end.
    status: Option<String>,
    degraded: bool,
}

/// A pass on which another holder takes `lock_of(&dir)` just before call `at`,
/// and lets it go once the pass waits for it, `change` made by then. `None`
/// when the pass didn't wait, or made the effect before it did.
fn waited_on(
    effect: Effect,
    change: Change,
    at: usize,
    lock_of: impl Fn(&Path) -> PathBuf,
) -> Option<Waited> {
    let (c, dir) = ready(effect);
    let lock_path = lock_of(&dir);
    let (blocked, over) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    // Set when the change is made before the effect: the call it's made
    // before, and the settled successes then.
    let before: Rc<Cell<Option<(usize, usize)>>> = Rc::default();
    let (wait, ended, seen, calls) = (
        Arc::clone(&blocked),
        Arc::clone(&over),
        Rc::clone(&before),
        Cell::new(0),
    );
    let (ledger, changed) = (dir.clone(), Cell::new(false));
    let root = c.dir.path().to_path_buf();
    c.hub.watch(move |hub| {
        let call = calls.replace(calls.get() + 1);
        if call == at {
            let lock = open_lock(&lock_path);
            if lock.try_lock().is_err() {
                return;
            }
            let waited_for = lock_path.clone();
            let (wait, ended) = (Arc::clone(&wait), Arc::clone(&ended));
            std::thread::spawn(move || {
                while !ended.load(SeqCst) {
                    if awaited(&waited_for) {
                        wait.store(true, SeqCst);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                let _ = lock.unlock();
            });
        }
        if wait.load(SeqCst) && !changed.replace(true) && !done(effect, hub, &ledger) {
            seen.set(Some((call, settled(hub))));
            change.make(hub, &root);
        }
    });
    let reports = c.pass(jobs::now(), false);
    over.store(true, SeqCst);
    let (after, successes) = before.get()?;
    Some(Waited {
        after,
        acted: done(effect, &c.hub, &dir),
        granted: settled(&c.hub) > successes,
        error: reports
            .into_iter()
            .find(|r| r.pr == 3)
            .and_then(|r| r.error),
        status: crate::api::Source::statuses(&c.hub, REPO, &super::head(3))
            .unwrap()
            .into_iter()
            .find(|s| s.context == SETTLED)
            .map(|s| s.state),
        degraded: ops(&dir)
            .iter()
            .any(|o| matches!(o.op.body, Body::Degraded { .. })),
    })
}

fn waited(effect: Effect, change: Change, at: usize) -> Option<Waited> {
    waited_on(effect, change, at, |dir| dir.join("lock"))
}

/// `effect` with each change made as the pass waits after its last call
/// outside `lock_of`: the wait for the hold the effect is made under.
fn refused_on(effect: Effect, changes: &[Change], lock_of: impl Fn(&Path) -> PathBuf) {
    let last = *free_on(effect, &lock_of)
        .last()
        .expect("a call outside the lock");
    let mut wrong = Vec::new();
    for &change in changes {
        let got =
            waited_on(effect, change, last, &lock_of).expect("the pass waited before its effect");
        // The train itself takes out a PR whose settled status was withdrawn,
        // and a paused repository's train doesn't step.
        let left = effect == Effect::Step && (change == Change::Withdrawn || change.pauses());
        if got.acted
            || got.granted
            || got.status.as_deref() != Some("pending")
            || (got.error.is_none() && !left)
            || (change == Change::Unreadable && !got.degraded)
        {
            wrong.push(format!("{effect:?}, {change:?}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn refused(effect: Effect, changes: &[Change]) {
    refused_on(effect, changes, |dir| dir.join("lock"));
}

#[test]
fn a_merge_isnt_made_on_what_the_pass_saw_before_it_waited() {
    unblocked(120, || {
        refused(
            Effect::Merge,
            &[
                Change::R2,
                Change::Hold,
                Change::ChangesRequested,
                Change::Thread,
                Change::BaseMoved,
                Change::EvidenceGone,
                Change::Withdrawn,
                Change::Unreadable,
                Change::RepoPaused,
                Change::MachinePaused,
            ],
        );
    });
}

#[test]
fn a_join_isnt_made_on_what_the_pass_saw_before_it_waited() {
    unblocked(120, || {
        refused(
            Effect::Join,
            &[
                Change::R2,
                Change::Hold,
                Change::ChangesRequested,
                Change::Thread,
                Change::BaseMoved,
                Change::EvidenceGone,
                Change::Unreadable,
                Change::RepoPaused,
                Change::MachinePaused,
            ],
        );
    });
}

#[test]
fn a_train_isnt_stepped_on_what_the_pass_saw_before_it_waited() {
    unblocked(240, || {
        let changes = [
            Change::R2,
            Change::Hold,
            Change::ChangesRequested,
            Change::Thread,
            Change::BaseMoved,
            Change::EvidenceGone,
            Change::Withdrawn,
            Change::Unreadable,
            Change::RepoPaused,
            Change::MachinePaused,
        ];
        // Wait on the repository's train lock (taken before the step).
        let repo: conary_core::op::Repo = REPO.parse().unwrap();
        refused_on(Effect::Step, &changes, |dir| {
            crate::train::lock_path(dir, &repo)
        });
        // And wait on the ledger's writer lock at the last ledger wait before
        // the merge: no wait for the ledger's lock comes after the last look.
        let free = free(Effect::Step);
        let idx = free.partition_point(|&call| waited(Effect::Step, Change::Hold, call).is_some());
        let last_wait = free[idx
            .checked_sub(1)
            .expect("step waited on the ledger lock before landing")];
        let mut wrong = Vec::new();
        for &change in &changes {
            let got =
                waited(Effect::Step, change, last_wait).expect("the pass waited before its effect");
            let left = change == Change::Withdrawn || change.pauses();
            if got.acted
                || got.granted
                || got.status.as_deref() != Some("pending")
                || (got.error.is_none() && !left)
                || (change == Change::Unreadable && !got.degraded)
            {
                wrong.push(format!("Step (ledger lock), {change:?}: {got:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    });
}

// The rule at every wait a pass makes before its effect, not only the last:
// changes the looks read, made at each. Changes made anywhere between two
// waits are made at the second, so one pass each is enough.
#[test]
fn no_wait_of_a_pass_comes_between_a_look_and_what_it_permits() {
    unblocked(300, || {
        let mut wrong = Vec::new();
        for effect in EFFECTS {
            let free = free(effect);
            // What the scope reads, and what only the evidence's look does.
            for change in [Change::Hold, Change::EvidenceGone] {
                let mut waits = 0;
                let mut at = free[0];
                while let Some(&next) = free.iter().find(|&&call| call >= at) {
                    let got = match waited(effect, change, next) {
                        Some(got) => got,
                        // A train step holds no ledger lock during its final
                        // looks and merge; `waited` returning `None` proves
                        // zero ledger-lock waits remain before `Call::Land`.
                        None if effect == Effect::Step => break,
                        None => {
                            panic!("{effect:?}, {change:?}: the pass didn't wait at call {next}")
                        }
                    };
                    waits += 1;
                    if got.acted || got.granted {
                        wrong.push(format!("{effect:?}, {change:?}, at {next}: {got:?}"));
                    }
                    at = got.after.max(next + 1);
                }
                assert!(waits > 1, "{effect:?}, {change:?}: {waits} waits");
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    });
}
