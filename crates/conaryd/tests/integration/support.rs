//! What the tests running conaryd itself share: a ledger, the flow's
//! configuration, a signed delivery, and conaryd, run as a machine runs it.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use conary_core::Store;
use conary_core::id::ChangeId;
use conary_core::log;
use conary_core::op::{Actor, ActorKind, Body};
use ring::hmac;
use rustix::net::{self, AddressFamily, SocketFlags, SocketType};
use serde_json::{Value, json};

pub const SECRET: &str = "a-webhook-secret-that-stays-unlogged";

/// A ledger in `dir` holding PR 1.
pub fn ledger(dir: &Path) {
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

/// A local address nothing answers on until a conaryd given it listens
/// there, and that nothing else takes first. Its port stays held, while this
/// process runs, by a socket bound with `SO_REUSEADDR` that never listens:
/// Linux gives a held port to no other socket that binds port 0 or connects,
/// in this process or another, while a listener that sets `SO_REUSEADDR`
/// (as `TcpListener::bind` does) may still take it. A port read from a
/// listener that's then dropped may be anyone's by the time conaryd binds
/// it: another test's conaryd, answering this test's requests.
pub fn free() -> SocketAddr {
    static HELD: Mutex<Vec<OwnedFd>> = Mutex::new(Vec::new());
    let socket = net::socket_with(
        AddressFamily::INET,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .unwrap();
    net::sockopt::set_socket_reuseaddr(&socket, true).unwrap();
    net::bind(&socket, &SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = SocketAddr::try_from(net::getsockname(&socket).unwrap()).unwrap();
    HELD.lock().unwrap().push(socket);
    addr
}

/// The mailbox in `data`'s `flow.db`, in the shape `events.json` kept it,
/// read as `cn flow db mailbox show` reads it: nothing before conaryd made
/// it.
pub fn mailbox(data: &Path) -> Value {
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

/// The flow's configuration for repository `o/r`, written in `root` as
/// `events.json`: its webhook at `listen`, GitHub at `api`, its data in
/// `root`'s `data`.
pub fn events_config(root: &Path, listen: SocketAddr, api: &str) -> PathBuf {
    std::fs::write(root.join("secret"), SECRET).unwrap();
    std::fs::write(root.join("flow.json"), "{}").unwrap();
    std::fs::write(root.join("policy.json"), "{}").unwrap();
    let config = json!({
        "listen": listen.to_string(),
        "secret_path": root.join("secret"),
        "repos": ["o/r"],
        "data": root.join("data"),
        "flow_config": root.join("flow.json"),
        "policy": root.join("policy.json"),
        // Given the repository as its last argument, it prints one token
        // (`tokeno/r`), so a pass reaches GitHub.
        "token_command": "printf %s token",
        "worker": root.join("cn"),
        "api": api,
    });
    let path = root.join("events.json");
    std::fs::write(&path, config.to_string()).unwrap();
    path
}

/// conaryd, its log piped, reaching GitHub with no proxy.
pub fn conaryd() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_conaryd"));
    command.stderr(Stdio::piped());
    for proxy in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        command.env_remove(proxy).env_remove(proxy.to_lowercase());
    }
    command
}

/// Kills conaryd however the test ends.
pub struct Daemon(pub Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Daemon {
    /// What conaryd logged, once it has ended.
    pub fn log(&mut self) -> String {
        let mut err = String::new();
        self.0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        err
    }

    /// Panics, with its log, if conaryd has ended.
    pub fn alive(&mut self) {
        if let Some(status) = self.0.try_wait().unwrap() {
            panic!("conaryd stopped ({status}):\n{}", self.log());
        }
    }

    /// Posts pull request 1's event to the webhook at `listen` as delivery
    /// `delivery`, with `extra` in its body, waiting up to ten seconds for
    /// the listener to come up: the answer's status line, and the
    /// signature it was sent with.
    pub fn deliver(
        &mut self,
        listen: SocketAddr,
        delivery: &str,
        extra: Value,
    ) -> (String, String) {
        let body = serde_json::to_vec(&json!({
            "repository": {"full_name": "o/r"},
            "pull_request": {"number": 1},
            "extra": extra,
        }))
        .unwrap();
        let started = Instant::now();
        let mut stream = loop {
            match TcpStream::connect(listen) {
                Ok(stream) => break stream,
                Err(_) if started.elapsed() < Duration::from_secs(10) => {
                    self.alive();
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("the webhook listener never came up: {e}"),
            }
        };
        let signed = signature(&body);
        write!(
            stream,
            "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nX-Hub-Signature-256: {signed}\r\nX-GitHub-Delivery: {delivery}\r\nX-GitHub-Event: pull_request\r\n\r\n",
            body.len(),
        )
        .unwrap();
        stream.write_all(&body).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        (answer.lines().next().unwrap_or_default().to_owned(), signed)
    }
}

/// What [`free`] leans on: nothing answers at its address, the kernel gives
/// its port to nothing else, and a conaryd's listener still takes it.
#[test]
fn a_free_port_is_held_for_a_listener_alone() {
    let addr = free();
    let refused = TcpStream::connect(addr).unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
    let plain = net::socket_with(
        AddressFamily::INET,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .unwrap();
    assert_eq!(net::bind(&plain, &addr), Err(rustix::io::Errno::ADDRINUSE));
    for _ in 0..2000 {
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert_ne!(other.local_addr().unwrap(), addr);
    }
    let listener = std::net::TcpListener::bind(addr).unwrap();
    let mut sent = TcpStream::connect(addr).unwrap();
    sent.write_all(b"x").unwrap();
    let mut got = [0];
    listener.accept().unwrap().0.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"x");
}
