//! The mailbox's writes: what the machine's pause lets start is told with
//! no write transaction open, and a change of one repository's rows is a
//! statement on those rows, not the mailbox read whole and written back.

use std::cell::RefCell;
use std::path::Path;

use rusqlite::{Connection, TransactionBehavior};

use super::{Queue, mailbox};
use crate::events::Kick;
use crate::events::store::{self, DB, Open};
use crate::flow::persist::Data;
use crate::flow::{Grant, Pause, Record, SETTLED, Scope};

thread_local! {
    /// Run as the take looks at which repos have work to take off, on its
    /// thread: what a test does while the gate is being told.
    pub(super) static GATING: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
}

/// Runs `probe` whenever this thread's takes tell their gate.
fn while_gating(probe: impl FnMut() + 'static) {
    GATING.with_borrow_mut(|p| *p = Some(Box::new(probe)));
}

fn pause(root: &Path) {
    let paused = Pause {
        scope: Scope::Machine,
        reason: "the machine is moving".into(),
        at: 0,
    };
    crate::flow::pause::pause_machine(root, &paused).unwrap();
}

/// `repo`'s PR 3, granted permission to land: work to take off.
fn granted(root: &Path, repo: &str) {
    let data = Data::open(root, &repo.parse().unwrap()).unwrap();
    let mut record = Record::default();
    record.live.insert(Grant::new("h", SETTLED));
    data.save(3, &record).unwrap();
}

/// A connection to the queue's database beside the worker's, as the
/// webhook listener or `cn flow db` has, that waits on no writer.
fn beside(root: &Path) -> Connection {
    let conn = Connection::open(root.join(DB)).unwrap();
    conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    conn
}

/// Telling which repos the machine's pause lets start reads each one's
/// records. It's done before the take's write transaction begins, so no
/// other writer of `flow.db` waits on it.
#[test]
fn a_paused_take_tells_its_gate_with_no_write_transaction_open() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let queue = Queue::open(&root).unwrap();
    granted(&root, "o/granted");
    queue
        .kick(Kick {
            repo: "o/granted".into(),
            pr: None,
        })
        .unwrap();
    pause(&root);
    let at = root.clone();
    let wrote = std::rc::Rc::new(RefCell::new(None));
    let seen = wrote.clone();
    while_gating(move || {
        let mut conn = beside(&at);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate);
        *seen.borrow_mut() = Some(tx.map(|_| ()).map_err(|e| e.to_string()));
    });
    assert_eq!(queue.take(10).unwrap().unwrap().repo, "o/granted");
    GATING.with_borrow_mut(|p| *p = None);
    assert_eq!(
        *wrote.borrow(),
        Some(Ok(())),
        "the gate held the write lock"
    );
}

/// A repo another connection writes while the gate is told wasn't looked
/// at: it's held for that take, and the new pause isn't recorded as acted
/// on, so the next take, which sees it, starts it if it has work to take
/// off.
#[test]
fn a_repo_written_while_the_gate_is_told_starts_at_the_next_take() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let queue = Queue::open(&root).unwrap();
    granted(&root, "o/late");
    queue
        .kick(Kick {
            repo: "o/early".into(),
            pr: None,
        })
        .unwrap();
    pause(&root);
    let at = root.clone();
    while_gating(move || {
        mailbox::kick(&beside(&at), "o/late").unwrap();
    });
    assert_eq!(queue.take(10).unwrap(), None);
    GATING.with_borrow_mut(|p| *p = None);
    let mut conn = store::connect(&root, Open::Existing).unwrap();
    let state = mailbox::read(&mut conn).unwrap();
    assert!(state.pending.contains("o/late"), "{state:?}");
    assert_eq!(
        state.machine_pause, None,
        "acted on a pause it didn't see whole"
    );
    assert_eq!(queue.take(10).unwrap().unwrap().repo, "o/late");
    let state = mailbox::read(&mut conn).unwrap();
    assert!(state.machine_pause.is_some());
}

/// A kick, a status event and an owned status write their own rows and
/// read nothing else of the mailbox: a value elsewhere in it that doesn't
/// read, which a whole read would refuse, doesn't stop them.
#[test]
fn one_repos_change_writes_its_rows_and_reads_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let queue = Queue::open(root).unwrap();
    beside(root)
        .execute(
            "INSERT INTO mailbox_global (key, value_json) VALUES ('limited', 'not json')",
            [],
        )
        .unwrap();
    queue
        .kick(Kick {
            repo: "O/Kicked".into(),
            pr: None,
        })
        .unwrap();
    queue.status("o/status", 7).unwrap();
    queue.own_status("o/status", 8, 100).unwrap();
    let conn = beside(root);
    let pending: bool = conn
        .query_row(
            "SELECT pending FROM mailbox_repos WHERE repo = 'o/kicked'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(pending);
    assert!(mailbox::owned(&conn, "o/status", 8).unwrap());
    let events: i64 = conn
        .query_row(
            "SELECT count(*) FROM status_events WHERE repo = 'o/status' AND status_id = 7",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(events, 1);
    // The whole mailbox doesn't read, and a take, which reads it whole,
    // says so.
    assert!(queue.take(10).is_err());
}

/// A failed pass's recovery is booked by one statement on its row: its
/// backoff doubles with each failure in a row, no sooner than GitHub's
/// limit, which holds every repository until the later of it and one
/// already booked. One not running is an error, and nothing is written.
#[test]
fn a_failed_pass_books_its_recovery_on_its_row() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let queue = Queue::open(root).unwrap();
    let kick = || {
        queue
            .kick(Kick {
                repo: "o/r".into(),
                pr: None,
            })
            .unwrap()
    };
    kick();
    let work = queue.take(0).unwrap().unwrap();
    let first = queue.fail(&work, 1000, None).unwrap();
    assert_eq!((first.at, first.attempts), (1060, 1));
    assert_eq!(queue.recovery("O/R").unwrap(), Some(first));
    assert!(queue.fail(&work, 1000, None).is_err());
    assert_eq!(queue.recovery("o/r").unwrap(), Some(first));

    kick();
    let work = queue.take(2000).unwrap().unwrap();
    let second = queue.fail(&work, 2000, Some(5000)).unwrap();
    assert_eq!((second.at, second.attempts), (7000, 2));
    assert_eq!(queue.limited(2000).unwrap(), Some(7000));

    // Every repository is held until the limit, so none starts before it.
    kick();
    assert_eq!(queue.take(7000).unwrap().unwrap().repo, "o/r");
    let work = super::Work { repo: "o/r".into() };
    let third = queue.fail(&work, 7000, Some(10)).unwrap();
    assert_eq!((third.at, third.attempts), (7240, 3));
    assert_eq!(queue.limited(7000).unwrap(), Some(7010));
    assert_eq!(queue.limited(7010).unwrap(), None);

    // A kick sets the dirty bit and keeps the recovery booked.
    kick();
    assert_eq!(queue.recovery("o/r").unwrap(), Some(third));
}
