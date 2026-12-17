//! conaryd stopped by SIGTERM or SIGINT, in each of its roles: it takes
//! nothing new, lets what it's running end, drops what it holds, and exits
//! 0. A second signal ends it at once.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};

use crate::support::{Daemon, conaryd, free, ledger};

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

/// The ledger's socket, a client connected and idle: SIGTERM ends its
/// connection rather than waiting out its idle time, and conaryd exits 0.
#[test]
fn sigterm_stops_the_socket_with_an_idle_client_connected() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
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
    let client = loop {
        match UnixStream::connect(&socket) {
            Ok(client) => break client,
            Err(_) if started.elapsed() < Duration::from_secs(10) => {
                daemon.alive();
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("conaryd never listened: {e}"),
        }
    };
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

/// conaryd running the gate-reuse lookup from `root`, at `listen`.
fn lookup(root: &Path, listen: SocketAddr) -> Daemon {
    let config = json!({
        "listen": listen.to_string(),
        "repos": ["o/r"],
        "token_command": "echo token",
        "signer": "example/ci/.github/workflows/gate.yml",
        "api": format!("http://{}", free()),
    });
    std::fs::write(root.join("gate-reuse.json"), config.to_string()).unwrap();
    ledger(&root.join("ledger"));
    let mut daemon = Daemon(
        conaryd()
            .arg("--ledger")
            .arg(root.join("ledger"))
            .arg("--socket")
            .arg(root.join("run/conaryd.sock"))
            .arg("--gate-reuse-config")
            .arg(root.join("gate-reuse.json"))
            .arg("--index-dir")
            .arg(root.join("index"))
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    while TcpStream::connect(listen).is_err() {
        daemon.alive();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "it never listened"
        );
        thread::sleep(Duration::from_millis(20));
    }
    daemon
}

/// The gate-reuse lookup on its own stops on SIGINT, and exits 0.
#[test]
fn sigint_stops_the_gate_reuse_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let mut daemon = lookup(dir.path(), free());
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
    let listen = free();
    let mut daemon = lookup(dir.path(), listen);
    let mut held = TcpStream::connect(listen).unwrap();
    write!(
        held,
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\n"
    )
    .unwrap();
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

/// A handler that panics loses its own connection alone: the listener
/// answers the next, and still stops cleanly when asked.
#[test]
fn a_handler_that_panics_spoils_neither_the_listener_nor_its_stop() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = conaryd::signal::Stop::new().unwrap();
    let serving = stop.clone();
    let first = std::sync::atomic::AtomicBool::new(true);
    let (done, served) = mpsc::channel();
    thread::spawn(move || {
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            conaryd::reuse::serve(listener, &serving, |_, _| {
                if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    panic!("a lookup that panics");
                }
                conary_github::reuse::Reply {
                    status: 200,
                    body: json!({}),
                }
            })
        }));
        done.send(matches!(ended, Ok(Ok(())))).unwrap();
    });
    let post = || {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        write!(
            stream,
            "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    assert_eq!(post(), "", "the panicking lookup was answered");
    assert!(post().starts_with("HTTP/1.1 200"));
    stop.ask();
    assert_eq!(
        served.recv_timeout(STOP_WITHIN),
        Ok(true),
        "the listener's stop carried the panic"
    );
}
