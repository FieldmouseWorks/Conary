//! conaryd stopped by SIGTERM or SIGINT: it takes nothing new, lets what
//! it's running end, drops what it holds, and exits 0. A second signal ends it
//! at once.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde_json::Value;

use crate::support::{Daemon, conaryd, ledger};

/// How long a stop may take here: far less than a connection's idle time
/// (60 seconds), so an idle client that held conaryd up fails it.
const STOP_WITHIN: Duration = Duration::from_secs(20);

fn send(daemon: &Daemon, signal: Signal) {
    kill_process(Pid::from_child(&daemon.0), signal).unwrap();
}

/// How conaryd ended, within `within`, and what it logged.
fn ended(daemon: &mut Daemon, within: Duration) -> (ExitStatus, String) {
    let started = Instant::now();
    loop {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            return (status, daemon.log());
        }
        assert!(
            started.elapsed() < within,
            "conaryd didn't stop within {within:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// conaryd serving the ledger's Unix socket from `root`.
fn socket_daemon(root: &Path) -> (Daemon, PathBuf) {
    ledger(&root.join("ledger"));
    let socket = root.join("run/conaryd.sock");
    let mut daemon = Daemon(
        conaryd()
            .arg("--ledger")
            .arg(root.join("ledger"))
            .arg("--socket")
            .arg(&socket)
            .arg("--index-dir")
            .arg(root.join("index"))
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    while UnixStream::connect(&socket).is_err() {
        daemon.alive();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "conaryd never listened"
        );
        thread::sleep(Duration::from_millis(20));
    }
    (daemon, socket)
}

/// The ledger's socket, a client connected and idle: SIGTERM ends its
/// connection rather than waiting out its idle time, and conaryd exits 0.
#[test]
fn sigterm_stops_the_socket_with_an_idle_client_connected() {
    let dir = tempfile::tempdir().unwrap();
    let (mut daemon, socket) = socket_daemon(dir.path());
    let client = UnixStream::connect(&socket).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    writeln!(
        &client,
        r#"{{"jsonrpc":"2.0","id":1,"method":"change.list"}}"#
    )
    .unwrap();
    let mut lines = BufReader::new(&client);
    let mut line = String::new();
    lines.read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], 1, "{reply}");

    send(&daemon, Signal::TERM);
    let (status, err) = ended(&mut daemon, STOP_WITHIN);
    assert!(status.success(), "conaryd ended {status}:\n{err}");
    // Its connection ended with it, answered.
    let mut rest = Vec::new();
    lines.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());
}

/// The ledger's socket stops on SIGINT, and exits 0.
#[test]
fn sigint_stops_the_socket() {
    let dir = tempfile::tempdir().unwrap();
    let (mut daemon, _socket) = socket_daemon(dir.path());
    send(&daemon, Signal::INT);
    let (status, err) = ended(&mut daemon, STOP_WITHIN);
    assert!(status.success(), "conaryd ended {status}:\n{err}");
    assert!(err.contains("SIGINT: stopping"), "{err}");
}

/// A second signal doesn't wait: conaryd ends by it, its in-flight
/// connection cut off, as it would have with no handler.
#[test]
fn a_second_signal_ends_conaryd_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let (mut daemon, socket) = socket_daemon(dir.path());
    let mut held = UnixStream::connect(&socket).unwrap();
    held.set_nonblocking(true).unwrap();
    let req = br#"{"jsonrpc":"2.0","id":1,"method":"change.list"}
"#;
    // Fill the server's reply buffer without reading so the worker thread
    // blocks inside write() until its 10s write timeout.
    loop {
        match held.write(req) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) => panic!("filling Unix socket buffer: {e}"),
        }
    }
    thread::sleep(Duration::from_millis(100));

    send(&daemon, Signal::TERM);
    thread::sleep(Duration::from_millis(200));
    daemon.alive();
    send(&daemon, Signal::INT);
    let (status, err) = ended(&mut daemon, STOP_WITHIN);
    drop(held);
    assert_eq!(
        status.signal(),
        Some(Signal::INT.as_raw()),
        "{status}:\n{err}"
    );
    assert!(err.contains("SIGINT: stopping now"), "{err}");
}
