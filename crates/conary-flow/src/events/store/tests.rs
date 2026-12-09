//! Opening `flow.db`: one at this build's schema is only checked, by reads,
//! so an open never waits on another connection's write.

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
