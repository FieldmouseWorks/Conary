//! conaryd on a socket in a temporary directory, answering a ledger that
//! moves while it serves.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use conary_core::Store;
use conary_core::id::ChangeId;
use conary_core::log;
use conary_core::op::{Actor, ActorKind, Body};
use conaryd::Limits;

/// A socket at `path` as a conaryd that's gone leaves one: bound, never
/// listening, so a connection to it is refused. A listener bound and dropped
/// here wouldn't do: a process another test starts meanwhile holds a copy of
/// it until it execs, and it takes connections till then.
fn left_behind(path: &Path) {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let socket = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .unwrap();
    rustix::net::bind(&socket, &SocketAddrUnix::new(path).unwrap()).unwrap();
    let refused = UnixStream::connect(path).unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
}

fn observe(store: &mut Store, pr: u64) {
    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: "o/r".parse().unwrap(),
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

/// A ledger holding PR 1, and conaryd serving it at `socket`.
fn daemon(dir: &Path, socket: &Path) -> Store {
    daemon_with(dir, socket, Limits::default())
}

fn daemon_with(dir: &Path, socket: &Path, limits: Limits) -> Store {
    let key = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
    let public = key.verifying_key();
    let lock = log::Lock::take(dir).unwrap();
    log::save_anchor(&lock, None, "c0").unwrap();
    let mut store = Store::open(lock, key, None).unwrap();
    observe(&mut store, 1);
    let ledger = std::sync::Arc::new(conaryd::Shared::opened(dir, public).unwrap());
    let bound = conaryd::bind(socket).unwrap();
    // Served until the test ends: nothing asks its stop.
    let stop = conaryd::signal::Stop::new().unwrap();
    thread::spawn(move || conaryd::serve(&bound.listener, ledger, limits, &stop));
    store
}

struct Client {
    lines: BufReader<UnixStream>,
    out: UnixStream,
}

impl Client {
    fn connect(socket: &Path) -> Self {
        let out = UnixStream::connect(socket).unwrap();
        // A daemon that never answers fails the test instead of hanging it.
        out.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        Self {
            lines: BufReader::new(out.try_clone().unwrap()),
            out,
        }
    }

    fn send(&mut self, line: &str) {
        writeln!(self.out, "{line}").unwrap();
    }

    fn reply(&mut self) -> Value {
        let mut line = String::new();
        self.lines.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(&request.to_string());
        let reply = self.reply();
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }

    fn prs(&mut self, id: u64) -> Vec<u64> {
        let reply = self.call(id, "change.list", json!({}));
        let list = reply["result"].as_array().unwrap();
        list.iter().map(|c| c["pr"].as_u64().unwrap()).collect()
    }
}

#[test]
fn a_connection_is_answered_in_order_from_the_ledger_as_it_moves() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("run/conaryd.sock");
    let ledger = dir.path().join("ledger");
    let mut store = daemon(&ledger, &socket);

    let mut one = Client::connect(&socket);
    assert_eq!(one.prs(1), [1]);
    // A notification is answered with nothing, a blank line skipped, and the
    // next request still answered in turn.
    one.send(r#"{"jsonrpc":"2.0","method":"change.list"}"#);
    one.send("");
    let got = one.call(2, "change.get", json!({"repo": "o/r", "pr": 1}));
    assert_eq!(got["result"]["url"], "https://github.com/o/r/pull/1");

    // An op recorded while it serves is in the next answer, on every
    // connection.
    observe(&mut store, 2);
    let mut two = Client::connect(&socket);
    assert_eq!(two.prs(3), [1, 2]);
    assert_eq!(one.prs(4), [1, 2]);
    let refused = one.call(5, "change.delete", json!({}));
    assert_eq!(refused["error"]["code"], -32601);
}

#[test]
fn a_line_too_long_is_refused_and_the_connection_closed() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("conaryd.sock");
    let _store = daemon(&dir.path().join("ledger"), &socket);
    let mut client = Client::connect(&socket);
    // Exactly what conaryd reads before it refuses, with no newline: it has
    // to refuse without waiting for one, and it closes the connection once
    // it has. Anything sent past these bytes could meet that close as a
    // broken pipe, or be left unread for this end to see as a reset.
    let long = vec![b'x'; usize::try_from(conaryd::MAX_LINE).unwrap() + 1];
    client.out.write_all(&long).unwrap();
    assert_eq!(client.reply()["error"]["code"], -32700);
    let mut rest = Vec::new();
    client.lines.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());
}

#[test]
fn a_connection_over_the_limit_is_refused_and_one_left_idle_is_closed() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("conaryd.sock");
    let limits = Limits {
        connections: 1,
        idle: Duration::from_millis(300),
        ..Limits::default()
    };
    let _store = daemon_with(&dir.path().join("ledger"), &socket, limits);
    let mut one = Client::connect(&socket);
    assert_eq!(one.prs(1), [1]);
    // One more than it takes: refused, and closed.
    let mut two = Client::connect(&socket);
    assert_eq!(two.reply()["error"]["code"], -32700);
    let mut rest = Vec::new();
    two.lines.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());
    // The first, left idle, is closed, which frees its place.
    let mut line = String::new();
    assert_eq!(one.lines.read_line(&mut line).unwrap(), 0);
    let mut three = Client::connect(&socket);
    assert_eq!(three.prs(2), [1]);
}

#[test]
fn of_conaryds_starting_at_once_one_listens() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("conaryd.sock");
    // Left behind by one that's gone, for all of them to find at once.
    left_behind(&socket);
    let starts: Vec<_> = (0..8)
        .map(|_| {
            let socket = socket.clone();
            thread::spawn(move || conaryd::bind(&socket))
        })
        .collect();
    let bound: Vec<_> = starts.into_iter().map(|t| t.join().unwrap()).collect();
    let (listening, refused): (Vec<_>, Vec<_>) = bound.into_iter().partition(Result::is_ok);
    assert_eq!(listening.len(), 1);
    for e in refused {
        assert_eq!(e.err().unwrap().kind(), std::io::ErrorKind::AddrInUse);
    }
    // The one that listens is the one answering, and its lock is its own.
    UnixStream::connect(&socket).unwrap();
    let lock = std::fs::metadata(dir.path().join("conaryd.sock.lock")).unwrap();
    assert_eq!(lock.permissions().mode() & 0o777, 0o600);

    // While it runs, what's at its path looks like a socket left behind
    // (what a second start probing before the first binds would see): the
    // second is still refused, by the lock.
    std::fs::remove_file(&socket).unwrap();
    left_behind(&socket);
    let e = conaryd::bind(&socket).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse, "{e}");
    drop(listening);
}

#[test]
fn a_socket_is_taken_over_only_from_a_daemon_thats_gone() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("conaryd.sock");
    // Left behind by one that's gone: taken over.
    left_behind(&socket);
    let live = conaryd::bind(&socket).unwrap();
    // Held by a conaryd that runs: refused, and left alone.
    let e = conaryd::bind(&socket).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse, "{e}");
    UnixStream::connect(&socket).unwrap();
    drop(live);
    // Answered on by something that isn't a conaryd holding the lock:
    // refused too.
    let other = UnixListener::bind(dir.path().join("other.sock")).unwrap();
    let e = conaryd::bind(&dir.path().join("other.sock")).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse, "{e}");
    drop(other);

    // Not a socket at all: refused, and kept.
    let file = dir.path().join("notes.txt");
    std::fs::write(&file, "mine").unwrap();
    assert!(conaryd::bind(&file).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
}

#[test]
fn webhook_http_queues_before_a_pass_and_refuses_bad_requests() {
    use conary_github::events::{Queue, Receiver};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let queue = Arc::new(Queue::open(dir.path()).unwrap());
    let receiver = Receiver::open(
        b"s".to_vec(),
        Box::new(|| Ok(vec!["o/r".into()])),
        dir.path(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = Arc::clone(&queue);
    let stop = conaryd::signal::Stop::new().unwrap();
    thread::spawn(move || conaryd::webhook::serve(listener, receiver, incoming, &stop).unwrap());
    let request = |method: &str, signature: &str, length: usize, body: &str| {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write!(stream, "{method} / HTTP/1.1\r\nHost: localhost\r\nContent-Length: {length}\r\nX-Hub-Signature-256: {signature}\r\nX-GitHub-Delivery: delivery\r\nX-GitHub-Event: pull_request\r\n\r\n{body}").unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).unwrap();
        out
    };
    let body = r#"{"repository":{"full_name":"o/r"},"pull_request":{"number":3}}"#;
    assert!(request("POST", "sha1=123", body.len(), body).starts_with("HTTP/1.1 401"));
    assert!(queue.take(1).unwrap().is_none());
    assert!(request("GET", "sha256=bad", 0, "").starts_with("HTTP/1.1 401"));
    assert!(request("POST", "sha256=bad", (1 << 20) + 1, "").starts_with("HTTP/1.1 413"));
    let signature = "sha256=a3958bff98fd2068bacfee43bba9e112334db91e40c49081bcbe2a11783775bc";
    let before = std::time::Instant::now();
    assert!(request("POST", signature, body.len(), body).starts_with("HTTP/1.1 202"));
    assert!(before.elapsed() < Duration::from_secs(2));
    assert!(queue.take(1).unwrap().is_some());
}

/// One ledger for the socket and the gate-reuse lookup: unopened, it reads
/// nothing until the first call, and then both read the one reader it
/// opened.
#[test]
fn the_socket_and_the_lookup_share_one_reader_opened_at_the_first_call() {
    let dir = tempfile::tempdir().unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
    let lock = log::Lock::take(dir.path()).unwrap();
    log::save_anchor(&lock, None, "c0").unwrap();
    let mut store = Store::open(lock, key.clone(), None).unwrap();
    observe(&mut store, 1);
    let socket = std::sync::Arc::new(conaryd::Shared::unopened(dir.path(), key.verifying_key()));
    let lookup = std::sync::Arc::clone(&socket);
    let before = log::lines_read();
    assert!(!socket.is_open());
    assert_eq!(log::lines_read(), before, "read before a call");
    let first = socket.refresh().unwrap();
    assert!(lookup.is_open());
    assert_eq!(log::lines_read() - before, 1);
    let again = lookup.refresh().unwrap();
    assert!(std::sync::Arc::ptr_eq(&first, &again), "a second reader");
    assert_eq!(log::lines_read() - before, 1, "read twice");
}

#[test]
fn bind_refuses_symlink_and_hardlinked_lockfile_and_tightens_mode() {
    let dir = tempfile::tempdir().unwrap();

    // Symlink at `<socket>.lock` must be refused, leaving its target untouched.
    let target = dir.path().join("target.txt");
    std::fs::write(&target, "keep").unwrap();
    let symlink_sock = dir.path().join("sym.sock");
    let symlink_lock = dir.path().join("sym.sock.lock");
    std::os::unix::fs::symlink(&target, &symlink_lock).unwrap();
    assert!(
        conaryd::bind(&symlink_sock).is_err(),
        "bind must refuse a symlink lockfile"
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");

    // Hard-linked `<socket>.lock` (nlink > 1) must be refused.
    let hardlink_sock = dir.path().join("hard.sock");
    let hardlink_lock = dir.path().join("hard.sock.lock");
    let other_link = dir.path().join("other.link");
    std::fs::write(&other_link, "").unwrap();
    std::fs::hard_link(&other_link, &hardlink_lock).unwrap();
    let err = conaryd::bind(&hardlink_sock).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");

    // Existing world-readable lockfile owned by us is tightened to 0600.
    let loose_sock = dir.path().join("loose.sock");
    let loose_lock = dir.path().join("loose.sock.lock");
    std::fs::write(&loose_lock, "").unwrap();
    std::fs::set_permissions(&loose_lock, std::fs::Permissions::from_mode(0o644)).unwrap();
    let bound = conaryd::bind(&loose_sock).unwrap();
    let mode = std::fs::metadata(&loose_lock).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    drop(bound);
}
