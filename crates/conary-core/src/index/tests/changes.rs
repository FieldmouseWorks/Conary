//! Changes come out of the index whole in the same few statements however
//! many there are, counted by SQLite itself.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::trace::{TraceEvent, TraceEventCodes};

use crate::Store;
use crate::id::{ChangeId, CommitId, RevisionId};
use crate::log;
use crate::notes::Links;
use crate::op::{Attest, Authority, Body, CheckKind, Degraded, Outcome, Repo};
use crate::policy::Class;
use crate::why::Onto;

use super::super::LedgerIndex;
use super::{actor, assert_equivalent, key, repo, setup_store};

fn hex(n: u64) -> CommitId {
    format!("{n:040x}").parse().unwrap()
}

/// Records changes `from..to` in `repo`: each with two revisions, evidence
/// on both, a class and a degradation on the second, and every other one
/// landed. Gives the trunk commits the landings made.
fn record(store: &mut Store, repo: &Repo, from: u64, to: u64) -> Vec<String> {
    let mut made = Vec::new();
    for n in from..to {
        let change = ChangeId::new().unwrap();
        let (base, first, second) = (hex(4 * n + 1), hex(4 * n + 2), hex(4 * n + 3));
        let revs = [
            RevisionId::new(&base, &first),
            RevisionId::new(&base, &second),
        ];
        let mut bodies = vec![
            Body::Observe {
                change,
                repo: repo.clone(),
                pr: n + 1,
                author: actor("alice", Some("sess-1")),
            },
            Body::Intent {
                change,
                summary: format!("change {n}"),
                body: "a body".into(),
                task: None,
            },
            Body::Revision {
                change,
                base: base.clone(),
                head: first,
            },
            Body::Revision {
                change,
                base: base.clone(),
                head: second,
            },
            Body::Classify {
                change,
                revision: revs[1],
                class: Class::R1,
                because: None,
                docs: false,
                policy: "pol".into(),
                raised: vec!["review".into()],
            },
            Body::Degraded {
                change,
                revision: revs[1],
                what: Degraded::Record,
                why: "a read failed".into(),
            },
        ];
        for (i, revision) in revs.into_iter().enumerate() {
            bodies.push(Body::Evidence {
                change,
                revision,
                kind: CheckKind::Ci,
                check: "cargo".into(),
                result: Outcome::Pass,
                source: format!("https://github.com/o/r/runs/{n}{i}"),
                attest: Some(Attest::Service {
                    statement: "stmt".into(),
                    key: "k".into(),
                    signature: "s".into(),
                }),
            });
        }
        if n % 2 == 0 {
            let after = hex(1 << 40 | n);
            made.push(after.to_string());
            bodies.push(Body::Land {
                change,
                revision: revs[1],
                before: base,
                after,
                by: Authority::Status {
                    login: "steward".into(),
                    id: None,
                },
                landed_at: None,
            });
        }
        for body in bodies {
            store.record(body).unwrap();
        }
    }
    let head = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head, "a").unwrap();
    made
}

/// How many statements SQLite starts on `index`'s connection while `f`
/// runs, and what `f` gave.
fn statements<T>(index: &LedgerIndex, f: impl FnOnce() -> T) -> (usize, T) {
    let count = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&count);
    let each = move |event: TraceEvent<'_>| {
        if let TraceEvent::Stmt(..) = event {
            counted.fetch_add(1, Ordering::Relaxed);
        }
    };
    let stmt = TraceEventCodes::SQLITE_TRACE_STMT;
    index.lock().conn.trace_v2(stmt, Some(each)).unwrap();
    let out = f();
    let off: Option<fn(TraceEvent<'_>)> = None;
    index.lock().conn.trace_v2(stmt, off).unwrap();
    (count.load(Ordering::Relaxed), out)
}

/// The statements each whole-change read of `repo` takes, and how many
/// changes or notes it gave.
fn reads(index: &LedgerIndex, repo: &Repo, made: &[String]) -> Vec<(usize, usize)> {
    let onto: Onto = made.iter().cloned().collect();
    vec![
        statements(index, || index.changes_in(None).unwrap().len()),
        statements(index, || index.changes_in(Some(repo)).unwrap().len()),
        statements(index, || {
            index.landings(repo, None, Links::Kept).unwrap().len()
        }),
        statements(index, || {
            index
                .landings(repo, Some(&onto), Links::Kept)
                .unwrap()
                .len()
        }),
    ]
}

#[test]
fn changes_come_out_whole_in_five_statements_however_many_there_are() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let mut store = setup_store(&ledger_dir);
    let r = repo("FieldmouseWorks/Conary");

    let mut made = record(&mut store, &r, 0, 4);
    let index = LedgerIndex::open(&ledger_dir, &index_dir, key().verifying_key()).unwrap();
    assert_eq!(
        reads(&index, &r, &made),
        [(5, 4), (5, 4), (5, 2), (5, 2)],
        "four changes, two landed"
    );

    made.extend(record(&mut store, &r, 4, 64));
    index.refresh().unwrap();
    assert_eq!(
        reads(&index, &r, &made),
        [(5, 64), (5, 64), (5, 32), (5, 32)],
        "sixty-four changes, thirty-two landed"
    );
    // A trunk commit of one landing alone brings that one.
    let one: Onto = made[7..8].iter().cloned().collect();
    let (_, notes) = statements(&index, || index.landings(&r, Some(&one), Links::Kept));
    assert_eq!(notes.unwrap()[0].landing.after.as_str(), made[7]);
    assert_equivalent(store.ledger(), &index, &["FieldmouseWorks/Conary"], &[]);
}
