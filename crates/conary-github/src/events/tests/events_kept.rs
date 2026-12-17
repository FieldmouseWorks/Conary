//! conaryd's passes keep one copy of the ledger between them and read the
//! log forward from it, never whole again on every pass
//! (FieldmouseWorks/Conary#699): a pass that writes, opened anchored, and
//! one that only reads. Each pass runs on this thread, so the log's lines it
//! read are counted ([`log::lines_read`]).
use super::github_http::{ANCHOR, Answer, GitHub};
use super::{Given, api};
use crate::anchor;
use crate::events::{FlowConfig, Queue, Runtime, Work};
use conary_core::id::ChangeId;
use conary_core::log::{self, lines_read};
use conary_core::op::{Actor, ActorKind, Body};
use conary_core::{Kept, Store};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

const REPO: &str = "o/b";
/// The ops another writer wrote before the first pass.
const OPS: u64 = 20;

/// GitHub over HTTP: [`REPO`] with no PRs, and the anchor repository.
fn serve() -> (Arc<GitHub>, String) {
    GitHub::serve(|method, path| {
        if method == "GET" && path.starts_with(&format!("/repos/{REPO}/pulls")) {
            Answer::ok(json!([]))
        } else {
            Answer::GitHub
        }
    })
}

fn runtime(root: &Path, base: &str, anchor_repo: Option<&str>) -> Runtime {
    std::fs::write(root.join("flow.json"), "{}").unwrap();
    std::fs::write(root.join("policy.json"), "{}").unwrap();
    Runtime {
        listen: "127.0.0.1:0".parse().unwrap(),
        secret_path: root.join("secret"),
        repos: vec![REPO.parse().unwrap()],
        data: root.join("data"),
        flow_config: FlowConfig::One(root.join("flow.json")),
        policy: root.join("policy.json"),
        token_command: "unused".into(),
        anchor_repo: anchor_repo.map(Into::into),
        worker: root.join("cn"),
        api: base.into(),
    }
}

/// Another writer of the ledger at `dir`, such as `cn`, with `n` ops
/// written about another repository.
fn other_writer(dir: &Path, n: u64) -> Store {
    let key = log::load_signing_key(&log::key_path(dir)).unwrap();
    let anchor = log::load_anchor(dir).unwrap();
    let mut store = Store::open(log::Lock::take(dir).unwrap(), key, anchor).unwrap();
    for pr in 0..n {
        observe(&mut store, pr);
    }
    store
}

fn observe(store: &mut Store, pr: u64) {
    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: "x/y".parse().unwrap(),
            pr,
            author: Actor {
                kind: ActorKind::Person,
                login: "someone".into(),
                id: None,
                session: None,
            },
        })
        .unwrap();
}

/// The log at `dir` put back as a new file with the very same bytes, as a
/// restore does.
fn replace(dir: &Path) {
    let copy = dir.join("copy");
    std::fs::copy(log::log_path(dir), &copy).unwrap();
    std::fs::rename(&copy, log::log_path(dir)).unwrap();
}

/// Passes that write, each opening the ledger anchored, read it whole once
/// across them: then each reads only what another writer appended since,
/// and sees it, and nothing twice. A log replaced is read whole again, and
/// one cut short under its anchor is refused, never read on from.
#[test]
fn anchored_passes_read_the_ledger_whole_once_and_then_forward() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_github, base) = serve();
    let ledger = root.join("ledger");
    anchor::init(&ledger, &log::key_path(&ledger), &api(&base), ANCHOR).unwrap();
    let mut other = other_writer(&ledger, OPS);
    let runtime = runtime(root, &base, Some(ANCHOR));
    let queue = Arc::new(Queue::open(&runtime.data).unwrap());
    let work = Work { repo: REPO.into() };
    // One for every pass, as conaryd's worker keeps it.
    let kept = Kept::new(&ledger);
    let pass = || {
        let before = lines_read();
        let passed = runtime.pass(&Given, &kept, &work, &queue, None);
        (passed, lines_read() - before)
    };
    let head = || log::load_anchor(&ledger).unwrap().map(|a| a.seq);

    let (passed, read) = pass();
    passed.unwrap();
    assert_eq!(read, OPS, "the first pass didn't read the log whole once");
    assert_eq!(head(), Some(OPS as usize));
    let (passed, read) = pass();
    passed.unwrap();
    assert_eq!(read, 0, "a pass with nothing appended read an op again");

    // A pass after an append reads it alone, and sees it: it anchors the
    // log at it.
    observe(&mut other, 100);
    let (passed, read) = pass();
    passed.unwrap();
    assert_eq!(read, 1, "a pass read more than the append");
    assert_eq!(head(), Some(OPS as usize + 1), "the pass didn't see it");
    let (passed, read) = pass();
    passed.unwrap();
    assert_eq!(read, 0, "a pass with nothing appended read an op again");

    // Replaced, the very same bytes: read whole again, once.
    replace(&ledger);
    let (passed, read) = pass();
    passed.unwrap();
    assert_eq!(read, OPS + 1, "a replaced log was read on from");
    let (passed, read) = pass();
    passed.unwrap();
    assert_eq!(read, 0);

    // Cut short by the op it's anchored at: refused, from a whole read.
    let text = std::fs::read_to_string(log::log_path(&ledger)).unwrap();
    let (cut, _) = text.trim_end().rsplit_once('\n').unwrap();
    std::fs::write(log::log_path(&ledger), format!("{cut}\n")).unwrap();
    let (passed, read) = pass();
    let refused = passed.unwrap_err().to_string();
    assert!(
        refused.contains(&format!("isn't op {} of the log", OPS + 1)),
        "{refused}"
    );
    assert_eq!(read, OPS, "a shorter log was read on from");
}

/// Passes that only read the ledger, with no anchor repository, do the
/// same without the writer lock: whole once, then only what was appended.
#[test]
fn passes_that_only_read_read_the_ledger_whole_once_and_then_forward() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_github, base) = serve();
    let ledger = root.join("ledger");
    super::ledger(&ledger);
    let mut other = other_writer(&ledger, OPS);
    let runtime = runtime(root, &base, None);
    let queue = Arc::new(Queue::open(&runtime.data).unwrap());
    let work = Work { repo: REPO.into() };
    let kept = Kept::new(&ledger);
    let pass = || {
        let before = lines_read();
        runtime.pass(&Given, &kept, &work, &queue, None).unwrap();
        lines_read() - before
    };
    let public = log::load_public_key(&log::public_path(&log::key_path(&ledger))).unwrap();
    // What the last pass gave back: read on from with nothing to read.
    let seen = || {
        let before = lines_read();
        let changes = kept.read(&public).unwrap().changes().count();
        assert_eq!(lines_read() - before, 0, "the pass gave back nothing");
        changes
    };

    assert_eq!(pass(), OPS, "the first pass didn't read the log whole once");
    assert_eq!(pass(), 0, "a pass with nothing appended read an op again");
    observe(&mut other, 100);
    assert_eq!(pass(), 1, "a pass read more than the append");
    assert_eq!(seen(), OPS as usize + 1, "the pass didn't see the append");
    assert_eq!(pass(), 0, "a pass with nothing appended read an op again");
    replace(&ledger);
    assert_eq!(pass(), OPS + 1, "a replaced log was read on from");
    assert_eq!(pass(), 0);
}

/// Another writer appends at each GitHub call of a pass that writes, in
/// turn: before its anchored open, while it holds the lock, and between its
/// writes and its publish. Wherever it lands, the pass and the next one
/// succeed, each reads nothing whole again, and what's kept after is the
/// ledger a whole read gives.
#[test]
fn another_writer_at_any_call_of_a_pass_leaves_what_is_kept_whole() {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    // Counting from here, no call is ever the one appended at.
    const DISARMED: usize = usize::MAX / 2;
    let mut at = 0;
    loop {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ledger = root.join("ledger");
        // The call to append at, counted from the armed pass's first.
        let calls = Arc::new(AtomicUsize::new(DISARMED));
        let other: Arc<Mutex<Option<Store>>> = Arc::default();
        let appending: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>> = Arc::default();
        let (_github, base) = {
            let (calls, other, appending) = (
                Arc::clone(&calls),
                Arc::clone(&other),
                Arc::clone(&appending),
            );
            GitHub::serve(move |method, path| {
                if calls.fetch_add(1, Ordering::SeqCst) == at {
                    // Beside the pass, never waited for here: the pass may
                    // hold the lock while it waits for this answer.
                    let other = Arc::clone(&other);
                    appending.lock().unwrap().push(std::thread::spawn(move || {
                        observe(other.lock().unwrap().as_mut().unwrap(), 100);
                    }));
                }
                if method == "GET" && path.starts_with(&format!("/repos/{REPO}/pulls")) {
                    Answer::ok(json!([]))
                } else {
                    Answer::GitHub
                }
            })
        };
        anchor::init(&ledger, &log::key_path(&ledger), &api(&base), ANCHOR).unwrap();
        *other.lock().unwrap() = Some(other_writer(&ledger, 5));
        let runtime = runtime(root, &base, Some(ANCHOR));
        let queue = Arc::new(Queue::open(&runtime.data).unwrap());
        let work = Work { repo: REPO.into() };
        let kept = Kept::new(&ledger);
        let public = log::load_public_key(&log::public_path(&log::key_path(&ledger))).unwrap();
        let pass = || {
            let before = lines_read();
            runtime
                .pass(&Given, &kept, &work, &queue, None)
                .unwrap_or_else(|e| panic!("at call {at}: {e}"));
            for appended in std::mem::take(&mut *appending.lock().unwrap()) {
                appended.join().unwrap();
            }
            lines_read() - before
        };
        let whole = || {
            conary_core::reader::read(&ledger, &public)
                .unwrap()
                .changes()
                .count()
        };
        let kept_is_whole = || {
            let before = lines_read();
            let changes = kept.read(&public).unwrap().changes().count();
            assert!(lines_read() - before <= 1, "at call {at}: read whole");
            assert_eq!(changes, whole(), "at call {at}: kept an older ledger");
        };
        assert_eq!(pass(), 5);
        // An unpublished op so the armed pass opens and publishes to the
        // anchor repository on every iteration, reaching `at >= 3`.
        observe(other.lock().unwrap().as_mut().unwrap(), 99);
        calls.store(0, Ordering::SeqCst);
        assert!(pass() <= 2, "at call {at}: the armed pass read whole");
        let made = calls.swap(DISARMED, Ordering::SeqCst);
        kept_is_whole();
        assert!(pass() <= 1, "at call {at}: the pass after read whole");
        kept_is_whole();
        assert_eq!(whole(), 7, "at call {at}: the other writer's op is missing");
        if at + 1 >= made {
            break;
        }
        at += 1;
    }
    assert!(at >= 3, "a pass made {} calls", at + 1);
}

/// Two repositories' passes, through the worker's own entry, share the one
/// copy: the second repository's first pass reads nothing the first's read.
#[test]
fn every_repositorys_pass_reads_the_one_kept_copy() {
    const SECOND: &str = "o/c";
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_github, base) = GitHub::serve(|method, path| {
        let pulls = [REPO, SECOND]
            .iter()
            .any(|repo| path.starts_with(&format!("/repos/{repo}/pulls")));
        if method == "GET" && pulls {
            Answer::ok(json!([]))
        } else {
            Answer::GitHub
        }
    });
    let ledger = root.join("ledger");
    anchor::init(&ledger, &log::key_path(&ledger), &api(&base), ANCHOR).unwrap();
    let mut other = other_writer(&ledger, OPS);
    let runtime = Runtime {
        repos: vec![REPO.parse().unwrap(), SECOND.parse().unwrap()],
        token_command: crate::tokens::tests::script(root, "echo t"),
        ..runtime(root, &base, Some(ANCHOR))
    };
    let path = root.join("events.json");
    std::fs::write(&path, serde_json::to_vec(&runtime).unwrap()).unwrap();
    let live = crate::events::Live::open(&path).unwrap();
    let queue = Arc::new(Queue::open(&runtime.data).unwrap());
    let kept = Kept::new(&ledger);
    let pass = |repo: &str| {
        let before = lines_read();
        live.work(
            &crate::events::Rest,
            &kept,
            &Work { repo: repo.into() },
            &queue,
            None,
        )
        .unwrap();
        lines_read() - before
    };
    assert_eq!(pass(REPO), OPS, "the first pass didn't read the log whole");
    assert_eq!(pass(SECOND), 0, "another repository's pass read it again");
    observe(&mut other, 100);
    assert_eq!(pass(REPO), 1);
    assert_eq!(pass(SECOND), 0, "another repository's pass read it again");
}
