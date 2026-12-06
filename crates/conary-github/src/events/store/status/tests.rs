//! Unit and integration tests for partial ledger read failures (`ledger_unread`
//! and `train_unread`) after `ledger-index.db` opens or `conaryd`'s socket
//! answers an earlier ask.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

use conary_core::index::{DB as INDEX_DB, LedgerIndex};
use conary_core::ledger::Ledger;
use conary_core::op::{Actor, ActorKind, Body, Member, Repo, Verdict};
use conary_core::policy::Class;
use conary_core::{CandidateId, ChangeId, CommitId, RevisionId, Store, TreeId, log::Lock, rpc};
use ed25519_dalek::SigningKey;
use rusqlite::Connection;
use serde_json::{Value, json};

use super::{
    IndexUnavailable, LedgerSource, LedgerUnavailable, LedgerUnread, Query, Socket,
    SocketUnavailable, inspect,
};
use crate::flow::{Data, Record, jobs};

const HANG: Duration = Duration::from_secs(30);
/// Budget for tests where a server answers PR 3 first and stalls on PR 4:
/// long enough that PR 3's local Unix-socket reply never races under CI load,
/// short enough to stay fast.
const PARTIAL_TIMEOUT_BUDGET: Duration = Duration::from_secs(1);

fn commit(ch: &str) -> CommitId {
    ch.repeat(40).parse().unwrap()
}

fn tree(ch: &str) -> TreeId {
    ch.repeat(40).parse().unwrap()
}

fn actor(login: &str) -> Actor {
    Actor {
        kind: ActorKind::Person,
        login: login.into(),
        id: Some(1),
        session: None,
    }
}

struct Seeded {
    tmp: tempfile::TempDir,
    data: PathBuf,
    ledger_dir: PathBuf,
    index_dir: PathBuf,
    repo: Repo,
    c3: ChangeId,
    c4: ChangeId,
    cand_in_flight: CandidateId,
    cand_red_alone: CandidateId,
}

impl Seeded {
    /// Seeds `flow.db` with PRs 3, 4, and 5 (PR 5 absent from the ledger), plus
    /// a real ledger and `ledger-index.db` where:
    /// - PR 3 (R2, raised `r2`) and PR 4 (R1) are seated on the train and in an
    ///   in-flight candidate `cand_in_flight`,
    /// - PR 6 is held `Red` alone on `cand_red_alone`.
    fn with_train() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let ledger_dir = tmp.path().join("ledger");
        let index_dir = tmp.path().join("index");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&ledger_dir).unwrap();

        let repo: Repo = "Owner/Repo".parse().unwrap();
        let store_data = Data::open(&data, &repo).unwrap();
        for pr in [3, 4, 5] {
            store_data.save(pr, &Record::default()).unwrap();
        }
        drop(store_data);

        let key = SigningKey::from_bytes(&[7u8; 32]);
        let verifying = key.verifying_key();
        let mut store = Store::open(Lock::take(&ledger_dir).unwrap(), key, None).unwrap();

        let c3 = ChangeId::new().unwrap();
        let c4 = ChangeId::new().unwrap();
        let c6 = ChangeId::new().unwrap();
        let r3 = RevisionId::new(&commit("1"), &commit("a"));
        let r4 = RevisionId::new(&commit("1"), &commit("b"));
        let r6 = RevisionId::new(&commit("1"), &commit("c"));
        let cand_red_alone = CandidateId::new().unwrap();
        let cand_in_flight = CandidateId::new().unwrap();

        let ops = [
            Body::Observe {
                change: c3,
                repo: repo.clone(),
                pr: 3,
                author: actor("alice"),
            },
            Body::Revision {
                change: c3,
                base: commit("1"),
                head: commit("a"),
            },
            Body::Classify {
                change: c3,
                revision: r3,
                class: Class::R1,
                because: Some("needs review".into()),
                docs: false,
                policy: "0".repeat(64),
                raised: vec!["review".into()],
            },
            Body::Observe {
                change: c4,
                repo: repo.clone(),
                pr: 4,
                author: actor("bob"),
            },
            Body::Revision {
                change: c4,
                base: commit("1"),
                head: commit("b"),
            },
            Body::Classify {
                change: c4,
                revision: r4,
                class: Class::R1,
                because: None,
                docs: false,
                policy: "0".repeat(64),
                raised: Vec::new(),
            },
            Body::Observe {
                change: c6,
                repo: repo.clone(),
                pr: 6,
                author: actor("carol"),
            },
            Body::Revision {
                change: c6,
                base: commit("1"),
                head: commit("c"),
            },
            // PR 6 joins and fails alone -> held Red (`red_alone`).
            Body::Join {
                change: c6,
                revision: r6,
                alone: true,
                raised: Vec::new(),
            },
            Body::Candidate {
                candidate: cand_red_alone,
                repo: repo.clone(),
                trunk: "main".into(),
                base: commit("1"),
                changes: vec![Member {
                    change: c6,
                    revision: r6,
                }],
                commit: commit("d"),
                tree: tree("e"),
                of: None,
            },
            Body::Verdict {
                candidate: cand_red_alone,
                verdict: Verdict::Red,
            },
            // PR 3 and PR 4 join and enter an in-flight candidate.
            Body::Join {
                change: c3,
                revision: r3,
                alone: false,
                raised: vec!["review".into()],
            },
            Body::Join {
                change: c4,
                revision: r4,
                alone: false,
                raised: Vec::new(),
            },
            Body::Candidate {
                candidate: cand_in_flight,
                repo: repo.clone(),
                trunk: "main".into(),
                base: commit("1"),
                changes: vec![
                    Member {
                        change: c3,
                        revision: r3,
                    },
                    Member {
                        change: c4,
                        revision: r4,
                    },
                ],
                commit: commit("f"),
                tree: tree("9"),
                of: None,
            },
        ];
        for op in ops {
            store.record(op).unwrap();
        }
        let head = store.head();
        conary_core::log::save_anchor(store.writer().unwrap().lock(), head, "a1").unwrap();
        drop(store);

        let _idx = LedgerIndex::open(&ledger_dir, &index_dir, verifying).unwrap();

        Self {
            tmp,
            data,
            ledger_dir,
            index_dir,
            repo,
            c3,
            c4,
            cand_in_flight,
            cand_red_alone,
        }
    }

    fn index_db(&self) -> PathBuf {
        self.index_dir.join(INDEX_DB)
    }

    fn exec_index(&self, sql: &str) {
        let conn = Connection::open(self.index_db()).unwrap();
        conn.execute(sql, []).unwrap();
    }

    fn inspect_index(&self, pr: Option<u64>) -> super::UnifiedStatus {
        inspect(&Query {
            data: &self.data,
            repo: &self.repo,
            pr,
            config: None,
            index_dir: &self.index_dir,
            socket: None,
            now: jobs::now(),
        })
        .unwrap()
    }

    fn inspect_socket(&self, socket: &Path, budget: Duration) -> super::UnifiedStatus {
        inspect(&Query {
            data: &self.data,
            repo: &self.repo,
            pr: None,
            config: None,
            index_dir: &self.tmp.path().join("no-index"),
            socket: Some(Socket {
                path: socket,
                budget,
            }),
            now: jobs::now(),
        })
        .unwrap()
    }
}

/// Healthy index + clean absence (PR 5 is not in the ledger): neither
/// `ledger_unread` nor `train_unread` is set or serialized.
#[test]
fn clean_index_and_clean_absence_emit_no_unread_fields() {
    let s = Seeded::with_train();
    let status = s.inspect_index(None);
    assert_eq!(status.ledger_source, LedgerSource::Index);
    assert_eq!(status.train_unread, None);
    let train = status.train.as_ref().unwrap();
    assert_eq!(train.seated_prs, vec![3, 4]);
    assert_eq!(train.in_flight.as_ref().unwrap().prs, vec![3, 4]);
    assert_eq!(train.red_alone, vec![s.cand_red_alone.to_string()]);

    let json = serde_json::to_value(&status).unwrap();
    assert_eq!(json.get("train_unread"), None, "{json}");
    assert_eq!(json.get("ledger_unavailable"), None, "{json}");

    // PR 3 & PR 4 are populated; PR 5 is cleanly absent (`Ok(None)`) with no
    // `ledger_unread`.
    let by_pr = |n: u64| status.details.iter().find(|d| d.pr == n).unwrap();
    assert_eq!(by_pr(3).class, Some(Class::R1));
    assert_eq!(by_pr(3).raises, vec!["review"]);
    assert_eq!(by_pr(3).ledger_unread, None);
    assert_eq!(by_pr(4).class, Some(Class::R1));
    assert_eq!(by_pr(4).ledger_unread, None);
    assert_eq!(by_pr(5).class, None);
    assert_eq!(by_pr(5).train, None);
    assert_eq!(by_pr(5).ledger_unread, None);
    for detail in json["details"].as_array().unwrap() {
        assert_eq!(detail.get("ledger_unread"), None, "{detail}");
    }

    // Also verify a repo with no train row (`idx.train` -> `Ok(None)`) sets
    // neither `train` nor `train_unread`.
    s.exec_index("DELETE FROM trains");
    let no_train = s.inspect_index(None);
    assert_eq!(no_train.ledger_source, LedgerSource::Index);
    assert_eq!(no_train.train, None);
    assert_eq!(no_train.train_unread, None);
    let json = serde_json::to_value(&no_train).unwrap();
    assert_eq!(json.get("train"), None, "{json}");
    assert_eq!(json.get("train_unread"), None, "{json}");
}

/// A `by_pr` decode error (and a SQLite column type error) after
/// `ReadOnlyLedgerIndex::open` succeeds reports `ledger_unread` on the
/// affected PR alone while leaving healthy PRs and cleanly absent PRs intact.
#[test]
fn index_by_pr_read_failure_reports_ledger_unread_only_on_affected_pr() {
    let s = Seeded::with_train();
    // Corrupt PR 3's `classes.raised_json` so `idx.by_pr` fails on PR 3, while
    // `trains`, `candidates`, and PR 4 remain valid.
    // Remove PR 3 from trains first so we isolate `by_pr` from `build_train_status`.
    s.exec_index("DELETE FROM trains");
    s.exec_index(&format!(
        "UPDATE classes SET raised_json = '{{not-json' WHERE change_id = '{}'",
        s.c3
    ));

    let status = s.inspect_index(None);
    assert_eq!(status.ledger_source, LedgerSource::Index);
    assert_eq!(status.train_unread, None);

    let d3 = status.details.iter().find(|d| d.pr == 3).unwrap();
    let d4 = status.details.iter().find(|d| d.pr == 4).unwrap();
    let d5 = status.details.iter().find(|d| d.pr == 5).unwrap();

    assert_eq!(d3.class, None);
    assert!(
        matches!(
            &d3.ledger_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg))) if msg.contains("invalid raised")
        ),
        "{:?}",
        d3.ledger_unread
    );
    assert_eq!(d4.class, Some(Class::R1));
    assert_eq!(d4.ledger_unread, None);
    assert_eq!(d5.class, None);
    assert_eq!(d5.ledger_unread, None);

    let json = serde_json::to_value(&status).unwrap();
    assert_eq!(json["ledger_source"], "index");
    assert!(
        json["details"][0]["ledger_unread"]["index"]["error"]
            .as_str()
            .is_some_and(|m| m.contains("invalid raised")),
        "{json}"
    );
    assert_eq!(json["details"][1].get("ledger_unread"), None, "{json}");
    assert_eq!(json["details"][2].get("ledger_unread"), None, "{json}");

    // Also verify a rusqlite read error (BLOB stored in TEXT `author_json`).
    s.exec_index(&format!(
        "UPDATE changes SET author_json = X'deadbeef' WHERE id = '{}'",
        s.c4
    ));
    let sqlite_err = s.inspect_index(Some(4));
    assert_eq!(sqlite_err.ledger_source, LedgerSource::Index);
    assert!(
        matches!(
            &sqlite_err.details[0].ledger_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg))) if msg.contains("sqlite")
        ),
        "{:?}",
        sqlite_err.details[0].ledger_unread
    );
}

/// A failed `idx.train` read sets top-level `train_unread`, keeps `train`
/// absent, and still answers per-PR facts from `idx.by_pr` and `flow.db`.
#[test]
fn index_train_read_failure_reports_train_unread_non_fatally() {
    let s = Seeded::with_train();
    s.exec_index("UPDATE trains SET data_json = '{not-json'");

    let status = s.inspect_index(None);
    assert_eq!(status.ledger_source, LedgerSource::Index);
    assert_eq!(status.train, None);
    assert!(
        matches!(
            &status.train_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg))) if msg.contains("invalid train")
        ),
        "{:?}",
        status.train_unread
    );
    // PR 3 and PR 4 still got their `class` / `raises` from `idx.by_pr`.
    let d3 = status.details.iter().find(|d| d.pr == 3).unwrap();
    let d4 = status.details.iter().find(|d| d.pr == 4).unwrap();
    assert_eq!(d3.class, Some(Class::R1));
    assert_eq!(d3.raises, vec!["review"]);
    assert_eq!(d3.train, None);
    assert_eq!(d3.ledger_unread, None);
    assert_eq!(d4.class, Some(Class::R1));
    assert_eq!(d4.ledger_unread, None);

    let json = serde_json::to_value(&status).unwrap();
    assert_eq!(json.get("train"), None, "{json}");
    assert!(
        json["train_unread"]["index"]["error"]
            .as_str()
            .is_some_and(|m| m.contains("invalid train")),
        "{json}"
    );
}

/// A failed `idx.change` inside `build_train_status` (`train.joined()` and
/// `in_flight.changes`) preserves readable seated PRs and reports
/// `train_unread`.
#[test]
fn index_train_change_read_failure_reports_train_unread_and_keeps_healthy_prs() {
    let s = Seeded::with_train();
    // Corrupt PR 4's row in `changes` so `idx.change(c4)` fails while
    // `idx.change(c3)` succeeds.
    s.exec_index(&format!(
        "UPDATE changes SET author_json = '{{bad' WHERE id = '{}'",
        s.c4
    ));

    let status = s.inspect_index(None);
    assert_eq!(status.ledger_source, LedgerSource::Index);
    let train = status.train.as_ref().unwrap();
    assert_eq!(train.seated_prs, vec![3]);
    assert_eq!(train.in_flight.as_ref().unwrap().prs, vec![3]);
    assert!(
        matches!(
            &status.train_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg))) if msg.contains("invalid author")
        ),
        "{:?}",
        status.train_unread
    );

    // PR 3 is unaffected; PR 4 also reports its own `by_pr` unread failure.
    let d3 = status.details.iter().find(|d| d.pr == 3).unwrap();
    let d4 = status.details.iter().find(|d| d.pr == 4).unwrap();
    assert_eq!(d3.class, Some(Class::R1));
    assert_eq!(d3.ledger_unread, None);
    assert_eq!(d4.class, None);
    assert!(
        matches!(
            &d4.ledger_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg))) if msg.contains("invalid author")
        ),
        "{:?}",
        d4.ledger_unread
    );

    // Also test `idx.change` failing inside `in_flight.changes` alone (not in
    // `train.joined()`): rewrite `trains.data_json` so only c3 is in `joined`,
    // while `cand_in_flight` still contains `[c3, c4]`.
    let conn = Connection::open(s.index_db()).unwrap();
    let train_json: String = conn
        .query_row("SELECT data_json FROM trains LIMIT 1", [], |r| r.get(0))
        .unwrap();
    let mut train_val: Value = serde_json::from_str(&train_json).unwrap();
    let c4_str = s.c4.to_string();
    train_val["joined"]
        .as_array_mut()
        .unwrap()
        .retain(|m| m["change"].as_str() != Some(c4_str.as_str()));
    conn.execute(
        "UPDATE trains SET data_json = ?1",
        [serde_json::to_string(&train_val).unwrap()],
    )
    .unwrap();
    drop(conn);

    let status = s.inspect_index(None);
    assert_eq!(status.ledger_source, LedgerSource::Index);
    let train = status.train.as_ref().unwrap();
    assert_eq!(train.seated_prs, vec![3]);
    assert_eq!(train.in_flight.as_ref().unwrap().prs, vec![3]);
    assert!(
        matches!(
            &status.train_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg))) if msg.contains("invalid author")
        ),
        "{:?}",
        status.train_unread
    );
}

/// A failed `idx.candidate` read affects both `build_train_status` (setting
/// `train_unread`) and `build_pr_train` (setting `ledger_unread` on PRs in the
/// ledger whose candidate membership couldn't be determined, while keeping clean
/// absence on PRs not in the ledger).
#[test]
fn index_candidate_read_failure_reports_train_unread_and_pr_ledger_unread() {
    let s = Seeded::with_train();
    s.exec_index(&format!(
        "UPDATE candidates SET data_json = '{{bad' WHERE id = '{}'",
        s.cand_in_flight
    ));

    let status = s.inspect_index(None);
    assert_eq!(status.ledger_source, LedgerSource::Index);
    let train = status.train.as_ref().unwrap();
    assert_eq!(train.seated_prs, vec![3, 4]);
    assert_eq!(train.in_flight, None);
    assert!(
        matches!(
            &status.train_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg))) if msg.contains("invalid candidate")
        ),
        "{:?}",
        status.train_unread
    );

    // PR 3 and PR 4 are in the ledger so `build_pr_train` needed the in-flight
    // candidate and couldn't read it; PR 5 is cleanly absent from the ledger.
    let d3 = status.details.iter().find(|d| d.pr == 3).unwrap();
    let d4 = status.details.iter().find(|d| d.pr == 4).unwrap();
    let d5 = status.details.iter().find(|d| d.pr == 5).unwrap();
    assert_eq!(d3.class, Some(Class::R1));
    assert_eq!(d3.train.as_ref().unwrap().seat_ahead, Some(0));
    assert!(!d3.train.as_ref().unwrap().in_candidate);
    assert!(
        matches!(
            &d3.ledger_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg))) if msg.contains("invalid candidate")
        ),
        "{:?}",
        d3.ledger_unread
    );
    assert!(
        matches!(
            &d4.ledger_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg))) if msg.contains("invalid candidate")
        ),
        "{:?}",
        d4.ledger_unread
    );
    assert_eq!(d5.ledger_unread, None);
}

/// A failed `idx.red_alone` read (with `train`, `change`, `candidate`, and
/// `by_pr` all succeeding) surfaces `train_unread` instead of silently
/// defaulting `red_alone` to empty.
#[test]
fn index_red_alone_read_failure_reports_train_unread() {
    let s = Seeded::with_train();
    // Make `latest_red_alone_candidate` fail to parse the red-alone candidate
    // id while leaving `trains`, `changes`, and `cand_in_flight` intact.
    s.exec_index(&format!(
        "UPDATE candidates SET id = 'not-a-candidate-id' WHERE id = '{}'",
        s.cand_red_alone
    ));

    let status = s.inspect_index(None);
    assert_eq!(status.ledger_source, LedgerSource::Index);
    let train = status.train.as_ref().unwrap();
    assert_eq!(train.seated_prs, vec![3, 4]);
    assert_eq!(train.in_flight.as_ref().unwrap().prs, vec![3, 4]);
    assert!(train.red_alone.is_empty());
    assert!(
        matches!(
            &status.train_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg))) if msg.contains("invalid candidate id")
        ),
        "{:?}",
        status.train_unread
    );
    // Every PR's own read succeeded.
    for d in &status.details {
        assert_eq!(d.ledger_unread, None, "PR {}: {:?}", d.pr, d.ledger_unread);
    }
}

/// A train whose `joined()` list references a missing change row (`idx.change`
/// returning `Ok(None)`) reports `train_unread` rather than silently omitting
/// the seat, while keeping readable seats and clean top-level absence intact.
#[test]
fn index_missing_joined_change_row_reports_train_unread() {
    let s = Seeded::with_train();
    s.exec_index(&format!("DELETE FROM changes WHERE id = '{}'", s.c4));

    let status = s.inspect_index(None);
    assert_eq!(status.ledger_source, LedgerSource::Index);
    let train = status.train.as_ref().unwrap();
    assert_eq!(train.seated_prs, vec![3]);
    assert_eq!(train.in_flight.as_ref().unwrap().prs, vec![3]);
    assert!(
        matches!(
            &status.train_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg)))
                if msg.contains("train references missing change")
                    && msg.contains(&s.c4.to_string())
        ),
        "{:?}",
        status.train_unread
    );
    // PR 3 is still readable; PR 5 (clean top-level absence) has no unread.
    let d3 = status.details.iter().find(|d| d.pr == 3).unwrap();
    let d5 = status.details.iter().find(|d| d.pr == 5).unwrap();
    assert_eq!(d3.class, Some(Class::R1));
    assert_eq!(d3.ledger_unread, None);
    assert_eq!(d5.class, None);
    assert_eq!(d5.ledger_unread, None);
}

/// An in-flight candidate referencing a missing change row (`idx.change`
/// returning `Ok(None)`) reports `train_unread` even when `train.joined()`
/// itself has no dangling references.
#[test]
fn index_missing_in_flight_candidate_change_row_reports_train_unread() {
    let s = Seeded::with_train();
    // Remove c4 from `trains.data_json.joined` so `train.joined()` resolves
    // cleanly, while `cand_in_flight.changes` still references c4.
    let conn = Connection::open(s.index_db()).unwrap();
    let train_json: String = conn
        .query_row("SELECT data_json FROM trains LIMIT 1", [], |r| r.get(0))
        .unwrap();
    let mut train_val: Value = serde_json::from_str(&train_json).unwrap();
    let c4_str = s.c4.to_string();
    train_val["joined"]
        .as_array_mut()
        .unwrap()
        .retain(|m| m["change"].as_str() != Some(c4_str.as_str()));
    conn.execute(
        "UPDATE trains SET data_json = ?1",
        [serde_json::to_string(&train_val).unwrap()],
    )
    .unwrap();
    conn.execute("DELETE FROM changes WHERE id = ?1", [&c4_str])
        .unwrap();
    drop(conn);

    let status = s.inspect_index(None);
    assert_eq!(status.ledger_source, LedgerSource::Index);
    let train = status.train.as_ref().unwrap();
    assert_eq!(train.seated_prs, vec![3]);
    assert_eq!(train.in_flight.as_ref().unwrap().prs, vec![3]);
    assert!(
        matches!(
            &status.train_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg)))
                if msg.contains("references missing change")
                    && msg.contains(&s.cand_in_flight.to_string())
                    && msg.contains(&c4_str)
        ),
        "{:?}",
        status.train_unread
    );
}

/// A train whose `in_flight` references a missing candidate row (`idx.candidate`
/// returning `Ok(None)`) reports both top-level `train_unread` and per-PR
/// `ledger_unread` for PRs in the ledger, while keeping clean top-level absence
/// (`PR 5`) free of `ledger_unread`.
#[test]
fn index_missing_in_flight_candidate_row_reports_train_and_pr_unread() {
    let s = Seeded::with_train();
    s.exec_index(&format!(
        "DELETE FROM candidates WHERE id = '{}'",
        s.cand_in_flight
    ));

    let status = s.inspect_index(None);
    assert_eq!(status.ledger_source, LedgerSource::Index);
    let train = status.train.as_ref().unwrap();
    assert_eq!(train.seated_prs, vec![3, 4]);
    assert_eq!(train.in_flight, None);
    assert!(
        matches!(
            &status.train_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg)))
                if msg.contains("train references missing candidate")
                    && msg.contains(&s.cand_in_flight.to_string())
        ),
        "{:?}",
        status.train_unread
    );

    let d3 = status.details.iter().find(|d| d.pr == 3).unwrap();
    let d4 = status.details.iter().find(|d| d.pr == 4).unwrap();
    let d5 = status.details.iter().find(|d| d.pr == 5).unwrap();
    assert_eq!(d3.class, Some(Class::R1));
    assert!(
        matches!(
            &d3.ledger_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg)))
                if msg.contains("train references missing candidate")
        ),
        "{:?}",
        d3.ledger_unread
    );
    assert!(
        matches!(
            &d4.ledger_unread,
            Some(LedgerUnread::Index(IndexUnavailable::Error(msg)))
                if msg.contains("train references missing candidate")
        ),
        "{:?}",
        d4.ledger_unread
    );
    assert_eq!(d5.class, None);
    assert_eq!(d5.ledger_unread, None);
}

/// Helper: spawns a Unix socket server answering each JSON-RPC line `n` with
/// `handler(n, line)`, waiting until the server thread is ready to accept
/// before returning.
fn spawn_socket_server(
    dir: &Path,
    handler: impl Fn(usize, &str) -> Option<String> + Send + 'static,
) -> (PathBuf, std::thread::JoinHandle<()>) {
    let path = dir.join("conaryd.sock");
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let _ = ready_tx.send(());
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        let mut out = stream.try_clone().unwrap();
        for (n, line) in BufReader::new(stream).lines().enumerate() {
            let Ok(line) = line else { return };
            if let Some(reply) = handler(n, &line) {
                let _ = writeln!(out, "{reply}");
            }
        }
    });
    ready_rx.recv().unwrap();
    (path, handle)
}

fn real_ledger_reply(ledger: &Ledger, line: &str) -> Option<String> {
    rpc::answer(line, |_| Ok::<_, String>(ledger))
}

/// Partial socket timeout: PR 3 is answered from a real ledger (`R2`), PR 4
/// stalls until `budget` runs out (`timed_out`), and PR 5 isn't asked again
/// and also records `timed_out`. `ledger_source` stays `"socket"`.
#[test]
fn partial_socket_timeout_after_answered_ask_reports_ledger_unread() {
    let s = Seeded::with_train();
    let key = SigningKey::from_bytes(&[7u8; 32]);
    let store = Store::open(Lock::take(&s.ledger_dir).unwrap(), key, None).unwrap();
    let ledger = store.ledger().clone();
    drop(store);

    let (sock, server) = spawn_socket_server(s.tmp.path(), move |n, line| {
        if n == 0 {
            real_ledger_reply(&ledger, line)
        } else {
            // Never answer PR 4; client closes on timeout.
            None
        }
    });

    let status = s.inspect_socket(&sock, PARTIAL_TIMEOUT_BUDGET);
    server.join().unwrap();

    assert_eq!(status.ledger_source, LedgerSource::Socket);
    let d3 = status.details.iter().find(|d| d.pr == 3).unwrap();
    let d4 = status.details.iter().find(|d| d.pr == 4).unwrap();
    let d5 = status.details.iter().find(|d| d.pr == 5).unwrap();
    assert_eq!(d3.class, Some(Class::R1));
    assert_eq!(d3.raises, vec!["review"]);
    assert_eq!(d3.ledger_unread, None);
    assert_eq!(d4.class, None);
    assert_eq!(
        d4.ledger_unread,
        Some(LedgerUnread::Socket(SocketUnavailable::TimedOut))
    );
    assert_eq!(d5.class, None);
    assert_eq!(
        d5.ledger_unread,
        Some(LedgerUnread::Socket(SocketUnavailable::TimedOut))
    );

    let json = serde_json::to_value(&status).unwrap();
    assert_eq!(json["ledger_source"], "socket");
    assert_eq!(json.get("ledger_unavailable"), None);
    assert_eq!(json["details"][0].get("ledger_unread"), None);
    assert_eq!(
        json["details"][1]["ledger_unread"],
        json!({"socket": "timed_out"})
    );
    assert_eq!(
        json["details"][2]["ledger_unread"],
        json!({"socket": "timed_out"})
    );
}

/// Partial socket refusal after an answered clean-absence ask (`"result": null`):
/// PR 3 has no `ledger_unread` (clean absence), while PR 4 and PR 5 report
/// `{"socket": "refused"}`.
#[test]
fn partial_socket_refused_after_clean_absence_reports_ledger_unread() {
    let s = Seeded::with_train();
    let empty_ledger = Ledger::default();

    let (sock, server) = spawn_socket_server(s.tmp.path(), move |n, line| {
        if n == 0 {
            real_ledger_reply(&empty_ledger, line)
        } else {
            Some(rpc::refused("conaryd is serving all it takes"))
        }
    });

    let status = s.inspect_socket(&sock, HANG);
    server.join().unwrap();

    assert_eq!(status.ledger_source, LedgerSource::Socket);
    let d3 = status.details.iter().find(|d| d.pr == 3).unwrap();
    let d4 = status.details.iter().find(|d| d.pr == 4).unwrap();
    let d5 = status.details.iter().find(|d| d.pr == 5).unwrap();
    assert_eq!(d3.class, None);
    assert_eq!(d3.ledger_unread, None);
    assert_eq!(
        d4.ledger_unread,
        Some(LedgerUnread::Socket(SocketUnavailable::Refused))
    );
    assert_eq!(
        d5.ledger_unread,
        Some(LedgerUnread::Socket(SocketUnavailable::Refused))
    );
}

/// Partial socket per-ask errors (JSON-RPC error before and after an answered
/// ask, plus a malformed change payload) affect only the failing PRs while
/// subsequent asks still succeed on the same connection.
#[test]
fn partial_socket_errors_report_only_failed_prs_including_error_before_answer() {
    let s = Seeded::with_train();
    let key = SigningKey::from_bytes(&[7u8; 32]);
    let store = Store::open(Lock::take(&s.ledger_dir).unwrap(), key, None).unwrap();
    let ledger = store.ledger().clone();
    drop(store);

    // PR 3 -> JSON-RPC error ("busy") BEFORE any ask succeeds.
    // PR 4 -> answered from real ledger (`R1`) -> flips `ledger_source` to `Socket`.
    // PR 5 -> malformed change payload (`a change that doesn't read: ...`).
    let (sock, server) = spawn_socket_server(s.tmp.path(), move |n, line| {
        let req: Value = serde_json::from_str(line).unwrap();
        let id = &req["id"];
        match n {
            0 => Some(
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "busy"}})
                    .to_string(),
            ),
            1 => real_ledger_reply(&ledger, line),
            _ => Some(json!({"jsonrpc": "2.0", "id": id, "result": {"current": 5}}).to_string()),
        }
    });

    let status = s.inspect_socket(&sock, HANG);
    server.join().unwrap();

    assert_eq!(status.ledger_source, LedgerSource::Socket);
    let d3 = status.details.iter().find(|d| d.pr == 3).unwrap();
    let d4 = status.details.iter().find(|d| d.pr == 4).unwrap();
    let d5 = status.details.iter().find(|d| d.pr == 5).unwrap();
    assert_eq!(
        d3.ledger_unread,
        Some(LedgerUnread::Socket(SocketUnavailable::Error(
            "busy".into()
        )))
    );
    assert_eq!(d4.class, Some(Class::R1));
    assert_eq!(d4.ledger_unread, None);
    assert!(
        matches!(
            &d5.ledger_unread,
            Some(LedgerUnread::Socket(SocketUnavailable::Error(msg)))
                if msg.starts_with("a change that doesn't read:")
        ),
        "{:?}",
        d5.ledger_unread
    );
}

/// Mid-batch disconnect after an answered ask: PR 3 succeeds, the daemon
/// closes the socket before answering PR 4, and PR 4 & PR 5 both record the
/// connection-closed error while `ledger_source` stays `"socket"`.
#[test]
fn partial_socket_eof_after_answered_ask_reports_ledger_unread() {
    let s = Seeded::with_train();
    let key = SigningKey::from_bytes(&[7u8; 32]);
    let store = Store::open(Lock::take(&s.ledger_dir).unwrap(), key, None).unwrap();
    let ledger = store.ledger().clone();
    drop(store);

    let sock = s.tmp.path().join("conaryd.sock");
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let _ = ready_tx.send(());
        let (stream, _) = listener.accept().unwrap();
        let mut out = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if let Some(reply) = real_ledger_reply(&ledger, &line) {
            writeln!(out, "{reply}").unwrap();
        }
        // Read PR 4's request so the client's write always completes, then
        // close the connection without answering.
        line.clear();
        reader.read_line(&mut line).unwrap();
    });
    ready_rx.recv().unwrap();

    let status = s.inspect_socket(&sock, HANG);
    server.join().unwrap();

    assert_eq!(status.ledger_source, LedgerSource::Socket);
    let d3 = status.details.iter().find(|d| d.pr == 3).unwrap();
    let d4 = status.details.iter().find(|d| d.pr == 4).unwrap();
    let d5 = status.details.iter().find(|d| d.pr == 5).unwrap();
    assert_eq!(d3.class, Some(Class::R1));
    assert_eq!(d3.ledger_unread, None);
    let expected = Some(LedgerUnread::Socket(SocketUnavailable::Error(
        "conaryd closed the connection unanswered".into(),
    )));
    assert_eq!(d4.ledger_unread, expected);
    assert_eq!(d5.ledger_unread, expected);
}

/// When NO socket ask succeeds, `ledger_source` is `"unavailable"` (carrying
/// `ledger_unavailable`) and per-PR `ledger_unread` stays omitted.
#[test]
fn whole_status_unavailable_omits_per_pr_ledger_unread() {
    let s = Seeded::with_train();
    let (sock, server) = spawn_socket_server(s.tmp.path(), |n, line| {
        if n == 0 {
            let req: Value = serde_json::from_str(line).unwrap();
            Some(
                json!({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32000, "message": "busy"}})
                    .to_string(),
            )
        } else {
            None
        }
    });

    let status = s.inspect_socket(&sock, Duration::from_millis(200));
    server.join().unwrap();

    assert_eq!(
        status.ledger_source,
        LedgerSource::Unavailable(LedgerUnavailable {
            index: IndexUnavailable::Absent,
            socket: SocketUnavailable::TimedOut,
        })
    );
    assert_eq!(status.train_unread, None);
    for d in &status.details {
        assert_eq!(d.ledger_unread, None, "PR {}: {:?}", d.pr, d.ledger_unread);
    }
}
