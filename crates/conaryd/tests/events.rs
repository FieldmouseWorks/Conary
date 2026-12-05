//! conaryd itself, its flow worker on, while GitHub is unavailable: the pass
//! it starts with fails and is booked for recovery, and a webhook's kick
//! waits for that recovery. The flow serves no ledger socket: that's the
//! plain conaryd's alone.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use conary_core::Store;
use conary_core::id::ChangeId;
use conary_core::log;
use conary_core::op::{Actor, ActorKind, Body};
use ring::hmac;
use serde_json::{Value, json};

const SECRET: &str = "a-webhook-secret-that-stays-unlogged";
const MARKER: &str = "a-body-marker-that-stays-unlogged";

/// A ledger in `dir` holding PR 1.
fn ledger(dir: &Path) {
    let lock = log::Lock::take(dir).unwrap();
    let key = log::load_or_create_key(&log::key_path(dir)).unwrap();
    log::save_anchor(&lock, None, "c0").unwrap();
    let mut store = Store::open(lock, key, None).unwrap();
    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: "o/r".parse().unwrap(),
            pr: 1,
            author: Actor {
                kind: ActorKind::Person,
                login: "someone".into(),
                id: None,
                session: None,
            },
        })
        .unwrap();
}

/// A local address nothing listens on, once its listener is dropped.
fn free() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

/// The mailbox in `data`'s `flow.db`, in the shape `events.json` kept it,
/// read as `cn flow db mailbox show` reads it: nothing before conaryd made
/// it.
fn mailbox(data: &Path) -> Value {
    conary_github::events::store::FlowDb::open(data)
        .and_then(|mut db| db.mailbox(None))
        .ok()
        .and_then(|m| serde_json::to_value(m).ok())
        .unwrap_or_default()
}

fn signature(body: &[u8]) -> String {
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, SECRET.as_bytes()), body);
    let hex: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256={hex}")
}

/// Kills conaryd however the test ends.
struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_pass_github_doesnt_answer_is_booked_and_the_flow_binds_no_socket() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ledger(&root.join("ledger"));
    let data = root.join("data");
    std::fs::write(root.join("secret"), SECRET).unwrap();
    std::fs::write(root.join("flow.json"), "{}").unwrap();
    std::fs::write(root.join("policy.json"), "{}").unwrap();
    let listen = free();
    let config = json!({
        "listen": listen.to_string(),
        "secret_path": root.join("secret"),
        "repos": ["o/r"],
        "data": data,
        "flow_config": root.join("flow.json"),
        "policy": root.join("policy.json"),
        "token_command": "echo token",
        "worker": root.join("cn"),
        // GitHub, down: nothing answers there.
        "api": format!("http://{}", free()),
    });
    std::fs::write(root.join("events.json"), config.to_string()).unwrap();
    let socket = root.join("run/conaryd.sock");
    let mut command = Command::new(env!("CARGO_BIN_EXE_conaryd"));
    command
        .arg("--ledger")
        .arg(root.join("ledger"))
        .arg("--socket")
        .arg(&socket)
        .arg("--events-config")
        .arg(root.join("events.json"))
        .stderr(Stdio::piped());
    for proxy in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        command.env_remove(proxy).env_remove(proxy.to_lowercase());
    }
    let mut daemon = Daemon(command.spawn().unwrap());
    let alive = |daemon: &mut Daemon| {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            let mut err = String::new();
            daemon
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            panic!("conaryd stopped ({status}) instead of booking recovery:\n{err}");
        }
    };

    // With no webhook yet, the pass conaryd starts with reads every repo,
    // in case a worker answered while it was down. It fails on GitHub, and
    // its repo's recovery is booked.
    let started = Instant::now();
    let state = |daemon: &mut Daemon| {
        alive(daemon);
        mailbox(&data)
    };
    let recovery = loop {
        let state = state(&mut daemon);
        if state["recovery"]["o/r"].is_object() {
            break state["recovery"]["o/r"].clone();
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "no recovery booked: {state}"
        );
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(recovery["attempts"], 1);

    let body = serde_json::to_vec(&json!({
        "repository": {"full_name": "o/r"},
        "pull_request": {"number": 1},
        "marker": MARKER,
    }))
    .unwrap();
    let signed = signature(&body);
    let mut stream = loop {
        match TcpStream::connect(listen) {
            Ok(stream) => break stream,
            Err(_) if started.elapsed() < Duration::from_secs(10) => {
                alive(&mut daemon);
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("the webhook listener never came up: {e}"),
        }
    };
    write!(
        stream,
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nX-Hub-Signature-256: {signed}\r\nX-GitHub-Delivery: one\r\nX-GitHub-Event: pull_request\r\n\r\n",
        body.len()
    )
    .unwrap();
    stream.write_all(&body).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 202"), "{answer}");

    // Its kick waits for the recovery, which stays as it was.
    let held = state(&mut daemon);
    assert_eq!(held["pending"], json!(["o/r"]), "{held}");
    assert_eq!(held["recovery"]["o/r"], recovery);

    // The socket it was given is the plain conaryd's: the flow binds none,
    // nor takes its lock.
    thread::sleep(Duration::from_millis(200));
    alive(&mut daemon);
    assert!(!socket.exists());
    assert!(!root.join("run/conaryd.sock.lock").exists());

    daemon.0.kill().unwrap();
    daemon.0.wait().unwrap();
    let mut err = String::new();
    daemon
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert!(
        err.contains("a flow pass of o/r failed (1 in a row)"),
        "{err}"
    );
    for kept in [SECRET, MARKER, signed.as_str(), "token"] {
        assert!(!err.contains(kept), "the log holds {kept:?}:\n{err}");
    }
}

/// The flow reads the ledger only in its passes, never as it starts: one
/// whose log doesn't verify starts all the same, with no socket, and its
/// pass fails and is booked.
#[test]
fn the_flow_starts_on_a_log_that_doesnt_verify_and_binds_no_socket() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let ledger_dir = root.join("ledger");
    ledger(&ledger_dir);
    // A line that isn't an op: the log no longer verifies.
    let mut log = std::fs::File::options()
        .append(true)
        .open(log::log_path(&ledger_dir))
        .unwrap();
    log.write_all(b"not an op\n").unwrap();
    let data = root.join("data");
    std::fs::write(root.join("secret"), SECRET).unwrap();
    std::fs::write(root.join("flow.json"), "{}").unwrap();
    std::fs::write(root.join("policy.json"), "{}").unwrap();
    let config = json!({
        "listen": free().to_string(),
        "secret_path": root.join("secret"),
        "repos": ["o/r"],
        "data": data,
        "flow_config": root.join("flow.json"),
        "policy": root.join("policy.json"),
        "token_command": "echo token",
        "worker": root.join("cn"),
        "api": format!("http://{}", free()),
    });
    std::fs::write(root.join("events.json"), config.to_string()).unwrap();
    let socket = root.join("run/conaryd.sock");
    let mut command = Command::new(env!("CARGO_BIN_EXE_conaryd"));
    command
        .arg("--ledger")
        .arg(&ledger_dir)
        .arg("--socket")
        .arg(&socket)
        .arg("--events-config")
        .arg(root.join("events.json"))
        .stderr(Stdio::piped());
    for proxy in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        command.env_remove(proxy).env_remove(proxy.to_lowercase());
    }
    let mut daemon = Daemon(command.spawn().unwrap());
    let started = Instant::now();
    loop {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            let mut err = String::new();
            daemon
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            panic!("conaryd didn't start ({status}):\n{err}");
        }
        let state = mailbox(&data);
        if state["recovery"]["o/r"].is_object() {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "no recovery booked: {state}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!socket.exists());
    assert!(daemon.0.try_wait().unwrap().is_none(), "conaryd stopped");
}
