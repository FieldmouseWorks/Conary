//! `conaryd` socket mode and gate-reuse mode running with `--index-dir`
//! (`LedgerIndex`, zero in-memory `Arc<Ledger>`).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use conary_core::id::{CandidateId, ChangeId, CommitId, RevisionId, TreeId};
use conary_core::index::{self, DB, TAG};
use conary_core::op::{Actor, ActorKind, Authority, Body, CheckKind, Member, Outcome};
use conary_core::{CandidateLookup, Store, log};
use conary_github::reuse::CONTRACT;
use conaryd::{Limits, Shared};

fn commit(c: &str) -> CommitId {
    c.repeat(40 / c.len()).parse().unwrap()
}

fn tree(c: &str) -> TreeId {
    c.repeat(40 / c.len()).parse().unwrap()
}

fn seed_ledger(dir: &Path) -> (Store, ed25519_dalek::VerifyingKey, ChangeId, RevisionId) {
    let lock = log::Lock::take(dir).unwrap();
    let key = log::load_or_create_key(&log::key_path(dir)).unwrap();
    let public = key.verifying_key();
    log::save_anchor(&lock, None, "c0").unwrap();
    let mut store = Store::open(lock, key, None).unwrap();
    let c1 = ChangeId::new().unwrap();
    let rev = RevisionId::new(&commit("1"), &commit("2"));
    let cand = CandidateId::new().unwrap();
    for (i, body) in [
        Body::Observe {
            change: c1,
            repo: "example/project".parse().unwrap(),
            pr: 1,
            author: Actor {
                kind: ActorKind::Agent,
                login: "alice".into(),
                id: Some(7),
                session: Some("sess-1".into()),
            },
        },
        Body::Intent {
            change: c1,
            summary: "index: serve conaryd from SQLite".into(),
            body: "zero in-memory ledger in daemon".into(),
            task: Some("example/project#1".into()),
        },
        Body::Revision {
            change: c1,
            base: commit("1"),
            head: commit("2"),
        },
        Body::Evidence {
            change: c1,
            revision: rev,
            kind: CheckKind::Ci,
            check: "cargo".into(),
            result: Outcome::Pass,
            source: "https://github.com/example/project/runs/1".into(),
            attest: None,
        },
        Body::Join {
            change: c1,
            revision: rev,
            alone: false,
            raised: Vec::new(),
        },
        Body::Candidate {
            candidate: cand,
            repo: "example/project".parse().unwrap(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![Member {
                change: c1,
                revision: rev,
            }],
            commit: commit("c"),
            tree: tree("7"),
            of: None,
        },
        Body::Land {
            change: c1,
            revision: rev,
            before: commit("1"),
            after: commit("3"),
            by: Authority::Status {
                login: "steward".into(),
                id: Some(1),
            },
            landed_at: Some(5_000),
        },
    ]
    .into_iter()
    .enumerate()
    {
        store.record_at(body, 1_000 + i as i64 * 100).unwrap();
    }
    let head = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head, "c1").unwrap();
    (store, public, c1, rev)
}

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn rpc_call(socket: &Path, id: u64, method: &str, params: Value) -> Value {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    writeln!(stream, "{req}").unwrap();
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], id, "{reply}");
    reply
}

#[test]
fn indexed_shared_serves_socket_and_gate_reuse_without_in_memory_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let socket = dir.path().join("run/conaryd.sock");
    let (mut store, public, c1, rev) = seed_ledger(&ledger_dir);

    let shared = Arc::new(Shared::opened_indexed(&ledger_dir, &index_dir, public).unwrap());
    assert!(shared.is_indexed());
    assert!(shared.is_open());
    assert!(index_dir.join(DB).is_file());
    assert!(index_dir.join(TAG).is_file());
    assert!(!ledger_dir.join(TAG).exists());

    // Gate-reuse CandidateLookup through Shared::candidates uses LedgerIndex.
    let view = shared.candidates().unwrap();
    let repo: conary_core::op::Repo = "EXAMPLE/PROJECT".parse().unwrap();
    assert_eq!(
        view.candidate_commits_for_tree(&repo, &"7".repeat(40))
            .unwrap(),
        vec!["c".repeat(40)]
    );

    let bound = conaryd::bind(&socket).unwrap();
    let served = Arc::clone(&shared);
    // Served until the test ends: nothing asks its stop.
    let stop = conaryd::signal::Stop::new().unwrap();
    thread::spawn(move || conaryd::serve(&bound.listener, served, Limits::default(), &stop));

    // All 5 RPC methods work over the socket.
    let got = rpc_call(&socket, 1, "change.get", json!({"change": c1.to_string()}));
    assert_eq!(got["result"]["pr"], 1);
    assert_eq!(got["result"]["status"], "landed");

    let list = rpc_call(&socket, 2, "change.list", json!({"status": "landed"}));
    assert_eq!(list["result"].as_array().unwrap().len(), 1);

    let ev = rpc_call(
        &socket,
        3,
        "evidence.query",
        json!({"change": c1.to_string(), "revision": rev.to_string()}),
    );
    assert_eq!(ev["result"].as_array().unwrap().len(), 1);

    let landings = rpc_call(&socket, 4, "landings", json!({"repo": "example/project"}));
    assert_eq!(landings["result"].as_array().unwrap().len(), 1);

    // Historical `at` streams ops.jsonl up to the requested time.
    let before_any = rpc_call(
        &socket,
        5,
        "at",
        json!({"time": 500, "method": "change.list"}),
    );
    assert_eq!(before_any["result"], json!([]));

    // Live append is picked up incrementally by the running indexed daemon.
    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: "example/project".parse().unwrap(),
            pr: 2,
            author: Actor {
                kind: ActorKind::Person,
                login: "bob".into(),
                id: None,
                session: None,
            },
        })
        .unwrap();
    let list2 = rpc_call(&socket, 6, "change.list", json!({}));
    assert_eq!(list2["result"].as_array().unwrap().len(), 2);
}

#[test]
fn conaryd_binary_runs_socket_and_gate_reuse_with_index_dir() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let socket_index = dir.path().join("socket-index");
    let reuse_index = dir.path().join("reuse-index");
    let socket = dir.path().join("run/conaryd.sock");
    let (_store, public, c1, _rev) = seed_ledger(&ledger_dir);

    // 1. Socket mode with --index-dir.
    let mut daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_conaryd"))
            .arg("--ledger")
            .arg(&ledger_dir)
            .arg("--socket")
            .arg(&socket)
            .arg("--index-dir")
            .arg(&socket_index)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    while UnixStream::connect(&socket).is_err() {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            let mut err = String::new();
            daemon
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            panic!("conaryd socket exited ({status}):\n{err}");
        }
        assert!(started.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(50));
    }

    let got = rpc_call(&socket, 1, "change.get", json!({"change": c1.to_string()}));
    assert_eq!(got["result"]["pr"], 1);
    assert!(socket_index.join(DB).is_file());
    assert!(socket_index.join(TAG).is_file());
    assert!(!ledger_dir.join(TAG).exists());
    let st = index::status(&socket_index, &ledger_dir, &public);
    assert_eq!(st.freshness, index::Freshness::Fresh);
    assert_eq!(st.changes, Some(1));
    drop(daemon);

    // 2. Gate-reuse mode with --index-dir.
    let listen = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let config = json!({
        "listen": listen.to_string(),
        "repos": ["example/project"],
        "token_command": "echo token",
        "signer": "example/ci/.github/workflows/gate.yml",
        "api": format!("http://{nothing}"),
    });
    let cfg_path = dir.path().join("gate-reuse.json");
    std::fs::write(&cfg_path, config.to_string()).unwrap();

    let mut reuse_daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_conaryd"))
            .arg("--ledger")
            .arg(&ledger_dir)
            .arg("--gate-reuse-config")
            .arg(&cfg_path)
            .arg("--index-dir")
            .arg(&reuse_index)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    while TcpStream::connect(listen).is_err() {
        if let Some(status) = reuse_daemon.0.try_wait().unwrap() {
            let mut err = String::new();
            reuse_daemon
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            panic!("conaryd gate-reuse exited ({status}):\n{err}");
        }
        assert!(started.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(50));
    }

    assert!(reuse_index.join(DB).is_file());
    assert!(reuse_index.join(TAG).is_file());
    let mut stream = TcpStream::connect(listen).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = "POST /gate-reuse HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}";
    stream.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");
    assert!(resp.contains(CONTRACT), "{resp}");
}

#[test]
fn lazy_default_index_fallback_serves_candidates_and_rpc_without_masking_log_errors() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let (mut store, public, c1, _rev) = seed_ledger(&ledger_dir);
    let blocker = dir.path().join("blocked");
    std::fs::write(&blocker, b"not a directory").unwrap();
    let unwritable = blocker.join("index");
    let repo: conary_core::op::Repo = "example/project".parse().unwrap();

    // 1. Default lazy handle falls back cleanly when index storage is unavailable.
    let lazy_default = Shared::unopened_indexed_or_memory(&ledger_dir, &unwritable, public);
    assert!(!lazy_default.is_open());
    assert!(lazy_default.is_indexed());

    let view = lazy_default.candidates().unwrap();
    assert!(lazy_default.is_open());
    assert!(!lazy_default.is_indexed());
    assert_eq!(
        view.candidate_commits_for_tree(&repo, &"7".repeat(40))
            .unwrap(),
        vec!["c".repeat(40)]
    );

    // Subsequent RPC calls and live appends continue using the cached Reader.
    let got = lazy_default
        .answer_rpc(None, "change.get", &json!({"change": c1.to_string()}))
        .unwrap();
    assert_eq!(got["pr"], 1);
    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: "example/project".parse().unwrap(),
            pr: 2,
            author: Actor {
                kind: ActorKind::Person,
                login: "bob".into(),
                id: None,
                session: None,
            },
        })
        .unwrap();
    let list = lazy_default
        .answer_rpc(None, "change.list", &json!({}))
        .unwrap();
    assert_eq!(list.as_array().unwrap().len(), 2);

    // 2. Explicit lazy --index-dir never falls back when index storage is unavailable.
    let lazy_explicit = Shared::unopened_indexed(&ledger_dir, &unwritable, public);
    assert!(lazy_explicit.candidates().is_err());
    assert!(
        lazy_explicit
            .answer_rpc(None, "change.list", &json!({}))
            .is_err()
    );
    assert!(!lazy_explicit.is_open());

    // 3. Corrupt ops.jsonl is never masked, whether the index dir is writable or not.
    let mut f = std::fs::File::options()
        .append(true)
        .open(log::log_path(&ledger_dir))
        .unwrap();
    f.write_all(b"not-valid-json\n").unwrap();
    drop(f);

    let writable = dir.path().join("writable-index");
    let corrupt_writable = Shared::unopened_indexed_or_memory(&ledger_dir, &writable, public);
    let err = corrupt_writable.candidates().err().unwrap();
    assert!(!corrupt_writable.is_open());
    assert!(err.contains("corrupt") || err.contains("line"), "{err}");

    let corrupt_unwritable = Shared::unopened_indexed_or_memory(&ledger_dir, &unwritable, public);
    let err = corrupt_unwritable.candidates().err().unwrap();
    assert!(!corrupt_unwritable.is_open());
    assert!(err.contains("corrupt") || err.contains("line"), "{err}");
}

#[test]
fn opened_default_index_falls_back_when_storage_becomes_unavailable_later() {
    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = dir.path().join("ledger");
    let eager_index = dir.path().join("eager-index");
    let lazy_index = dir.path().join("lazy-index");
    let explicit_index = dir.path().join("explicit-index");
    let (mut store, public, _c1, _rev) = seed_ledger(&ledger_dir);
    let repo: conary_core::op::Repo = "example/project".parse().unwrap();

    // 1. Open eager default, lazy default (then open via candidates), and explicit handles.
    let eager = Shared::opened_indexed_or_memory(&ledger_dir, &eager_index, public).unwrap();
    assert!(eager.is_open() && eager.is_indexed());

    let lazy = Shared::unopened_indexed_or_memory(&ledger_dir, &lazy_index, public);
    assert!(!lazy.is_open());
    let view = lazy.candidates().unwrap();
    assert!(lazy.is_open() && lazy.is_indexed());
    assert_eq!(
        view.candidate_commits_for_tree(&repo, &"7".repeat(40))
            .unwrap(),
        vec!["c".repeat(40)]
    );

    let explicit = Shared::opened_indexed(&ledger_dir, &explicit_index, public).unwrap();
    assert!(explicit.is_open() && explicit.is_indexed());

    // 2. Make all three index directories unavailable after open by replacing
    //    each with a regular file, then append a new change + candidate to the ledger.
    for p in [&eager_index, &lazy_index, &explicit_index] {
        std::fs::remove_dir_all(p).unwrap();
        std::fs::write(p, b"unavailable").unwrap();
    }
    let c2 = ChangeId::new().unwrap();
    let rev2 = RevisionId::new(&commit("3"), &commit("4"));
    let cand2 = CandidateId::new().unwrap();
    for body in [
        Body::Observe {
            change: c2,
            repo: repo.clone(),
            pr: 2,
            author: Actor {
                kind: ActorKind::Person,
                login: "bob".into(),
                id: None,
                session: None,
            },
        },
        Body::Revision {
            change: c2,
            base: commit("3"),
            head: commit("4"),
        },
        Body::Join {
            change: c2,
            revision: rev2,
            alone: false,
            raised: Vec::new(),
        },
        Body::Candidate {
            candidate: cand2,
            repo: repo.clone(),
            trunk: "main".into(),
            base: commit("3"),
            changes: vec![Member {
                change: c2,
                revision: rev2,
            }],
            commit: commit("d"),
            tree: tree("8"),
            of: None,
        },
    ] {
        store.record(body).unwrap();
    }
    let head = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head, "c2").unwrap();

    // 3. Eager default handle falls back cleanly on RPC and serves the new change.
    let list = eager.answer_rpc(None, "change.list", &json!({})).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert!(eager.is_open() && !eager.is_indexed());
    assert_eq!(
        eager
            .candidates()
            .unwrap()
            .candidate_commits_for_tree(&repo, &"8".repeat(40))
            .unwrap(),
        vec!["d".repeat(40)]
    );

    // 4. Already-opened lazy default handle also falls back cleanly on candidates().
    let lazy_view = lazy.candidates().unwrap();
    assert!(lazy.is_open() && !lazy.is_indexed());
    assert_eq!(
        lazy_view
            .candidate_commits_for_tree(&repo, &"8".repeat(40))
            .unwrap(),
        vec!["d".repeat(40)]
    );
    let lazy_list = lazy.answer_rpc(None, "change.list", &json!({})).unwrap();
    assert_eq!(lazy_list.as_array().unwrap().len(), 2);

    // 5. Explicit --index-dir handle must surface the storage error (no fallback).
    assert!(explicit.candidates().is_err());
    assert!(
        explicit
            .answer_rpc(None, "change.list", &json!({}))
            .is_err()
    );
    assert!(explicit.is_indexed());

    // 6. Real ops.jsonl corruption on an already-opened default handle is never masked.
    let healthy_index = dir.path().join("healthy-index");
    let default_corrupt =
        Shared::opened_indexed_or_memory(&ledger_dir, &healthy_index, public).unwrap();
    assert!(default_corrupt.is_indexed());
    let mut f = std::fs::File::options()
        .append(true)
        .open(log::log_path(&ledger_dir))
        .unwrap();
    f.write_all(b"not-valid-json\n").unwrap();
    drop(f);
    assert!(default_corrupt.candidates().is_err());
    assert!(
        default_corrupt
            .answer_rpc(None, "change.list", &json!({}))
            .is_err()
    );
    assert!(default_corrupt.is_indexed());
}
