//! Opening `flow.db`: one at this build's schema is only checked, by reads,
//! so an open never waits on another connection's write; and openers at
//! once put a legacy file aside once.

use std::time::Instant;

use rusqlite::{Connection, TransactionBehavior};

use super::{BUSY, DB, FlowDbError, Open, SCHEMA, connect};

/// Every open but the first finds the schema current. It takes no write
/// lock for a migration it doesn't need, so it opens at once while another
/// connection (the worker's mailbox change, a pass's record) is writing,
/// rather than waiting [`BUSY`] for it and failing.
#[test]
fn an_open_at_the_current_schema_doesnt_wait_on_a_writer() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    drop(connect(data, Open::Create).unwrap());
    let mut writer = Connection::open(data.join(DB)).unwrap();
    let held = writer
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    let started = Instant::now();
    let opened = connect(data, Open::Existing);
    let took = started.elapsed();
    held.rollback().unwrap();
    let conn = opened.unwrap();
    assert!(took < BUSY / 5, "the open waited {took:?} on a writer");
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA);
}

/// The open that skips the migration still checks the schema it trusts:
/// a database at [`SCHEMA`] missing a table of it is refused, untouched.
#[test]
fn a_current_schema_missing_a_table_is_still_refused() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let conn = connect(data, Open::Create).unwrap();
    conn.execute_batch("DROP TABLE failures").unwrap();
    drop(conn);
    match connect(data, Open::Existing) {
        // A refusal can name a file's owner by uid, so its words stay out of
        // the test's output.
        Err(FlowDbError::Refused(why)) => assert!(
            why.contains("its table failures is missing"),
            "refused, but not for the missing table"
        ),
        other => panic!("opened a damaged database: {:?}", other.map(|_| ())),
    }
}

fn names_in(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Two openers put one `.importing` aside at once: the one that imported
/// it has linked it to `.migrated` and not yet unlinked it when the other,
/// taking it for left by a stopped open, puts it aside too. It's kept
/// once, as `.migrated`, not again as `.migrated.1`.
#[test]
fn a_file_two_openers_put_aside_at_once_is_kept_once() {
    let dir = tempfile::tempdir().unwrap();
    let importing = dir.path().join("events.json.importing");
    let migrated = dir.path().join("events.json.migrated");
    std::fs::write(&importing, "{}").unwrap();
    // The first opener, between its link and its unlink.
    std::fs::hard_link(&importing, &migrated).unwrap();
    super::legacy::aside(&importing, &migrated).unwrap();
    // The first opener's unlink finds its name gone: put aside already.
    assert_eq!(
        std::fs::remove_file(&importing).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(names_in(dir.path()), ["events.json.migrated"]);
    assert_eq!(std::fs::read(&migrated).unwrap(), b"{}");
}

/// An earlier file put aside under the name is another file: kept, and the
/// new one goes beside it.
#[test]
fn a_file_put_aside_beside_an_earlier_one_takes_the_next_name() {
    let dir = tempfile::tempdir().unwrap();
    let importing = dir.path().join("events.json.importing");
    let migrated = dir.path().join("events.json.migrated");
    std::fs::write(&migrated, "earlier").unwrap();
    std::fs::write(&importing, "later").unwrap();
    super::legacy::aside(&importing, &migrated).unwrap();
    assert_eq!(
        names_in(dir.path()),
        ["events.json.migrated", "events.json.migrated.1"]
    );
    assert_eq!(std::fs::read(&migrated).unwrap(), b"earlier");
    assert_eq!(
        std::fs::read(dir.path().join("events.json.migrated.1")).unwrap(),
        b"later"
    );
}
