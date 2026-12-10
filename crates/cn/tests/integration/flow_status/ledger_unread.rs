//! End-to-end `cn flow status` tests for partial ledger read failures
//! (`details[].ledger_unread` and top-level `train_unread`) in both JSON and
//! `--human` output when `ledger_source` is already `"index"` or `"socket"`.
//!
//! As in `ledger_unavailable`, the `cn` binary has a fixed 2 s socket budget,
//! so answering-socket tests call [`unified::inspect`] with a generous budget
//! instead of racing the binary's 2 s timeout under load.
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use conary_core::index::{DB as INDEX_DB, LedgerIndex};
use conary_core::ledger::Ledger;
use conary_core::op::{Actor, ActorKind, Body, Member, Repo};
use conary_core::policy::Class;
use conary_core::{CandidateId, ChangeId, CommitId, RevisionId, Store, TreeId, log::Lock, rpc};
use conary_github::events::store::status as unified;
use conary_github::flow::{Data, Record, jobs};
use ed25519_dalek::SigningKey;
use serde_json::{Value, json};

fn commit(ch: &str) -> CommitId {
    ch.repeat(40).parse().unwrap()
}

fn tree(ch: &str) -> TreeId {
    ch.repeat(40).parse().unwrap()
}

/// Replaces a single unique ASCII substring inside a file with an equal-length
/// replacement so SQLite page structure stays valid while JSON decoding of that
/// single row fails cleanly after `ReadOnlyLedgerIndex::open` succeeds.
fn corrupt_unique_json_marker(path: &Path, needle: &str, replacement: &str) {
    assert_eq!(needle.len(), replacement.len());
    let mut bytes = std::fs::read(path).unwrap();
    let needle = needle.as_bytes();
    let hits: Vec<usize> = bytes
        .windows(needle.len())
        .enumerate()
        .filter_map(|(i, w)| (w == needle).then_some(i))
        .collect();
    assert_eq!(
        hits.len(),
        1,
        "expected unique marker {:?} in {}, found {} matches",
        std::str::from_utf8(needle).unwrap(),
        path.display(),
        hits.len()
    );
    bytes[hits[0]..hits[0] + needle.len()].copy_from_slice(replacement.as_bytes());
    std::fs::write(path, bytes).unwrap();
}

/// Seeds `flow.db` with PRs 3, 4, and 5 (PR 5 absent from the ledger), plus a
/// ledger and `ledger-index.db` where PR 3 (`R2`, raised `r2`) and PR 4 (`R1`)
/// are seated on the train and in an in-flight candidate.
struct Fixture {
    tmp: tempfile::TempDir,
    data: PathBuf,
    ledger_dir: PathBuf,
    index_dir: PathBuf,
    c4: ChangeId,
    cand: CandidateId,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let ledger_dir = tmp.path().join("ledger");
        let index_dir = tmp.path().join("index");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&ledger_dir).unwrap();

        let repo: Repo = "Owner/Repo".parse().unwrap();
        let flow = Data::open(&data, &repo).unwrap();
        for pr in [3, 4, 5] {
            flow.save(pr, &Record::default()).unwrap();
        }
        drop(flow);

        let key = SigningKey::from_bytes(&[9u8; 32]);
        let verifying = key.verifying_key();
        let mut store = Store::open(Lock::take(&ledger_dir).unwrap(), key, None).unwrap();

        let c3 = ChangeId::new().unwrap();
        let c4 = ChangeId::new().unwrap();
        let r3 = RevisionId::new(&commit("1"), &commit("a"));
        let r4 = RevisionId::new(&commit("1"), &commit("b"));
        let cand = CandidateId::new().unwrap();

        let ops = [
            Body::Observe {
                change: c3,
                repo: repo.clone(),
                pr: 3,
                author: Actor {
                    kind: ActorKind::Person,
                    login: "author-marker-pr3".into(),
                    id: Some(1),
                    session: None,
                },
            },
            Body::Revision {
                change: c3,
                base: commit("1"),
                head: commit("a"),
            },
            Body::Classify {
                change: c3,
                revision: r3,
                class: Class::R2,
                because: Some("sensitive path".into()),
                docs: false,
                policy: "0".repeat(64),
                raised: vec![conary_core::policy::R2_LABEL.into()],
            },
            Body::Observe {
                change: c4,
                repo: repo.clone(),
                pr: 4,
                author: Actor {
                    kind: ActorKind::Person,
                    login: "author-marker-pr4".into(),
                    id: Some(2),
                    session: None,
                },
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
            Body::Join {
                change: c3,
                revision: r3,
                alone: true,
                raised: vec![conary_core::policy::R2_LABEL.into()],
            },
            Body::Join {
                change: c4,
                revision: r4,
                alone: false,
                raised: Vec::new(),
            },
            Body::Candidate {
                candidate: cand,
                repo: repo.clone(),
                trunk: "main".into(),
                base: commit("1"),
                changes: vec![Member {
                    change: c3,
                    revision: r3,
                }],
                commit: commit("c"),
                tree: tree("d"),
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
            c4,
            cand,
        }
    }

    fn ledger(&self) -> Ledger {
        let key = SigningKey::from_bytes(&[9u8; 32]);
        let store = Store::open(Lock::take(&self.ledger_dir).unwrap(), key, None).unwrap();
        store.ledger().clone()
    }

    fn run_cn(&self, index: &Path, socket: Option<&Path>) -> (Value, String) {
        let spawn = |human: bool| -> Child {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_cn"));
            if human {
                cmd.arg("--human");
            }
            cmd.args(["flow", "status", "Owner/Repo", "--data"])
                .arg(&self.data)
                .arg("--index-dir")
                .arg(index);
            if let Some(socket) = socket {
                cmd.arg("--socket").arg(socket);
            }
            cmd.env_clear()
                .env("GITHUB_API_URL", "http://127.0.0.1:1")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let (json_child, human_child) = (spawn(false), spawn(true));
        let [json_bytes, human_bytes] = [json_child, human_child].map(|child| {
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        });
        (
            serde_json::from_slice(&json_bytes).unwrap(),
            String::from_utf8(human_bytes).unwrap(),
        )
    }

    fn inspect_socket(&self, socket: &Path, budget: Duration) -> Value {
        let missing = self.tmp.path().join("no-index");
        let read = unified::inspect(&unified::Query {
            data: &self.data,
            repo: &"Owner/Repo".parse().unwrap(),
            pr: None,
            config: None,
            index_dir: &missing,
            socket: Some(unified::Socket {
                path: socket,
                budget,
            }),
            now: jobs::now(),
        })
        .unwrap();
        serde_json::to_value(&read).unwrap()
    }

    fn serve_socket(
        &self,
        answer: impl Fn(usize, &str) -> Option<String> + Send + Sync + 'static,
    ) -> PathBuf {
        let path = self.tmp.path().join("conaryd.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let answer = std::sync::Arc::new(answer);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = ready_tx.send(());
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let answer = answer.clone();
                std::thread::spawn(move || {
                    let lines = BufReader::new(stream.try_clone().unwrap()).lines();
                    for (n, line) in lines.enumerate() {
                        let Ok(line) = line else { return };
                        if let Some(reply) = answer(n, &line) {
                            let _ = writeln!(&stream, "{reply}");
                        }
                    }
                });
            }
        });
        ready_rx.recv().unwrap();
        path
    }
}

/// End-to-end CLI check for index `by_pr` and `train` read failures: non-fatal,
/// `ledger_source` stays `"index"`, unread reasons appear in JSON and `--human`,
/// while healthy PRs and cleanly absent PR 5 omit `ledger_unread`.
#[test]
fn cli_reports_partial_index_by_pr_and_train_unread_in_json_and_human() {
    let f = Fixture::new();
    let db_path = f.index_dir.join(INDEX_DB);

    // 1. Corrupt PR 3's `author_json` row (`"author-marker-pr3"` -> invalid JSON).
    corrupt_unique_json_marker(&db_path, "\"author-marker-pr3\"", "{{{{{{{{{{{{{{{{{{{");

    let (json, human) = f.run_cn(&f.index_dir, None);
    assert_eq!(json["ledger_source"], "index", "{json}");
    assert_eq!(json.get("ledger_unavailable"), None, "{json}");
    // PR 3 is seated on the train, so `build_train_status`'s `idx.change` also
    // caught the corrupt row while keeping PR 4 seated.
    assert_eq!(json["train"]["seated_prs"], json!([4]), "{json}");
    assert!(
        json["train_unread"]["index"]["error"]
            .as_str()
            .is_some_and(|m| m.contains("invalid author")),
        "{json}"
    );
    assert!(
        json["details"][0]["ledger_unread"]["index"]["error"]
            .as_str()
            .is_some_and(|m| m.contains("invalid author")),
        "{json}"
    );
    assert_eq!(json["details"][1]["class"], "R1", "{json}");
    assert_eq!(json["details"][1].get("ledger_unread"), None, "{json}");
    // PR 5 is cleanly absent from the ledger: no `ledger_unread`.
    assert_eq!(json["details"][2].get("class"), None, "{json}");
    assert_eq!(json["details"][2].get("ledger_unread"), None, "{json}");

    assert!(
        human.lines().any(|l| {
            l.starts_with("  train: seated [#4],") && l.contains("[unread: index error:")
        }),
        "{human}"
    );
    assert!(
        human
            .lines()
            .any(|l| l.starts_with("  #3 ") && l.contains("[ledger unread: index error:")),
        "{human}"
    );
    assert!(
        human
            .lines()
            .any(|l| l.starts_with("  #4 ") && l.contains("class=R1") && !l.contains("unread")),
        "{human}"
    );
    assert!(
        human
            .lines()
            .any(|l| l.starts_with("  #5 ") && l.contains("class=-") && !l.contains("unread")),
        "{human}"
    );

    // 2. Now also corrupt `trains.data_json` so `idx.train` itself fails.
    corrupt_unique_json_marker(&db_path, "\"in_flight\":", "{{{{{{{{{{{{");

    let (json, human) = f.run_cn(&f.index_dir, None);
    assert_eq!(json["ledger_source"], "index", "{json}");
    assert_eq!(json.get("train"), None, "{json}");
    assert!(
        json["train_unread"]["index"]["error"]
            .as_str()
            .is_some_and(|m| m.contains("invalid train")),
        "{json}"
    );
    assert!(
        human
            .lines()
            .any(|l| l.starts_with("  train: unread (index error:")),
        "{human}"
    );
}

/// End-to-end CLI check for dangling internal train references (`train.joined`
/// pointing to a missing change row, and `train.in_flight` pointing to a
/// missing candidate row): non-fatal, `ledger_source` stays `"index"`, JSON
/// and `--human` surface `train_unread` (and per-PR `ledger_unread` for the
/// missing candidate), while clean top-level absence (PR 5) stays clean.
#[test]
fn cli_reports_dangling_train_change_and_candidate_references_in_json_and_human() {
    let f = Fixture::new();
    let db_path = f.index_dir.join(INDEX_DB);

    // 1. Replace PR 4's change id inside `trains.data_json.joined` with a valid
    //    fresh `ChangeId` absent from `changes`. (`c4` is not in `cand.changes`,
    //    so `"change":"<c4>"` appears uniquely in `trains.data_json`.)
    let missing_change = ChangeId::new().unwrap();
    corrupt_unique_json_marker(
        &db_path,
        &format!("\"change\":\"{}\"", f.c4),
        &format!("\"change\":\"{missing_change}\""),
    );

    let (json, human) = f.run_cn(&f.index_dir, None);
    assert_eq!(json["ledger_source"], "index", "{json}");
    assert_eq!(json["train"]["seated_prs"], json!([3]), "{json}");
    assert!(
        json["train_unread"]["index"]["error"]
            .as_str()
            .is_some_and(|m| m.contains("train references missing change")),
        "{json}"
    );
    assert_eq!(json["details"][0].get("ledger_unread"), None, "{json}");
    assert_eq!(json["details"][2].get("ledger_unread"), None, "{json}");
    assert!(
        human.lines().any(|l| {
            l.starts_with("  train: seated [#3],")
                && l.contains("[unread: index error: train references missing change")
        }),
        "{human}"
    );
    assert!(
        human
            .lines()
            .any(|l| l.starts_with("  #5 ") && l.contains("class=-") && !l.contains("unread")),
        "{human}"
    );

    // 2. Now also point `trains.data_json.in_flight` to a valid fresh
    //    `CandidateId` absent from `candidates`.
    let missing_cand = CandidateId::new().unwrap();
    corrupt_unique_json_marker(
        &db_path,
        &format!("\"in_flight\":\"{}\"", f.cand),
        &format!("\"in_flight\":\"{missing_cand}\""),
    );

    let (json, human) = f.run_cn(&f.index_dir, None);
    assert_eq!(json["ledger_source"], "index", "{json}");
    assert_eq!(json["train"].get("in_flight"), None, "{json}");
    assert!(
        json["details"][0]["ledger_unread"]["index"]["error"]
            .as_str()
            .is_some_and(|m| m.contains("train references missing candidate")),
        "{json}"
    );
    assert!(
        json["details"][1]["ledger_unread"]["index"]["error"]
            .as_str()
            .is_some_and(|m| m.contains("train references missing candidate")),
        "{json}"
    );
    // Clean top-level absence (PR 5) still has no `ledger_unread`.
    assert_eq!(json["details"][2].get("ledger_unread"), None, "{json}");
    assert!(
        human.lines().any(|l| {
            l.starts_with("  #3 ")
                && l.contains("[ledger unread: index error: train references missing candidate")
        }),
        "{human}"
    );
    assert!(
        human
            .lines()
            .any(|l| l.starts_with("  #5 ") && l.contains("class=-") && !l.contains("unread")),
        "{human}"
    );
}

/// Partial socket failures after an earlier ask succeeded: JSON-RPC error,
/// refused, and timed_out all surface per-PR `ledger_unread`, while clean
/// `"result": null` absence does not.
#[test]
fn partial_socket_error_refused_and_timeout_surface_per_pr_ledger_unread() {
    let f = Fixture::new();
    let ledger = f.ledger();
    let hang = Duration::from_secs(30);

    // Case A: PR 3 answered (`R2`), PR 4 JSON-RPC error ("busy"), PR 5 clean
    // absence (`"result": null`).
    let ledger_a = ledger.clone();
    let sock = f.serve_socket(move |n, line| {
        let req: Value = serde_json::from_str(line).unwrap();
        let id = &req["id"];
        match n {
            0 => rpc::answer(line, |_| Ok::<_, String>(&ledger_a)),
            1 => Some(
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "busy"}})
                    .to_string(),
            ),
            _ => Some(json!({"jsonrpc": "2.0", "id": id, "result": null}).to_string()),
        }
    });
    let json = f.inspect_socket(&sock, hang);
    assert_eq!(json["ledger_source"], "socket", "{json}");
    assert_eq!(json.get("ledger_unavailable"), None, "{json}");
    assert_eq!(json["details"][0]["class"], "R2", "{json}");
    assert_eq!(json["details"][0].get("ledger_unread"), None, "{json}");
    assert_eq!(
        json["details"][1]["ledger_unread"],
        json!({"socket": {"error": "busy"}}),
        "{json}"
    );
    assert_eq!(json["details"][2].get("ledger_unread"), None, "{json}");

    // Case B: PR 3 answered (`R2`), PR 4 refused -> PR 4 and PR 5 both report
    // `{"socket": "refused"}`.
    let ledger_b = ledger.clone();
    let sock = f.serve_socket(move |n, line| {
        if n == 0 {
            rpc::answer(line, |_| Ok::<_, String>(&ledger_b))
        } else {
            Some(rpc::refused("conaryd is serving all it takes"))
        }
    });
    let json = f.inspect_socket(&sock, hang);
    assert_eq!(json["ledger_source"], "socket", "{json}");
    assert_eq!(json["details"][0].get("ledger_unread"), None, "{json}");
    assert_eq!(
        json["details"][1]["ledger_unread"],
        json!({"socket": "refused"}),
        "{json}"
    );
    assert_eq!(
        json["details"][2]["ledger_unread"],
        json!({"socket": "refused"}),
        "{json}"
    );

    // Case C: PR 3 answered (`R2`), PR 4 never answers -> PR 4 and PR 5 both
    // report `{"socket": "timed_out"}`.
    let ledger_c = ledger;
    let sock = f.serve_socket(move |n, line| {
        if n == 0 {
            rpc::answer(line, |_| Ok::<_, String>(&ledger_c))
        } else {
            None
        }
    });
    let json = f.inspect_socket(&sock, Duration::from_secs(1));
    assert_eq!(json["ledger_source"], "socket", "{json}");
    assert_eq!(json["details"][0].get("ledger_unread"), None, "{json}");
    assert_eq!(
        json["details"][1]["ledger_unread"],
        json!({"socket": "timed_out"}),
        "{json}"
    );
    assert_eq!(
        json["details"][2]["ledger_unread"],
        json!({"socket": "timed_out"}),
        "{json}"
    );
}
