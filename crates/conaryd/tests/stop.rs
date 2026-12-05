//! conaryd stopped by SIGTERM or SIGINT, in each of its roles: it takes
//! nothing new, lets what it's running end, drops what it holds, and exits
//! 0, the flow's `flow.db` holding what its write-ahead log held. A second
//! signal ends it at once.

mod support;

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
use support::{Daemon, conaryd, events_config, free, ledger, mailbox};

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

/// The size of `data`'s `flow.db-wal`, 0 when it's gone.
fn wal(data: &Path) -> u64 {
    std::fs::metadata(data.join("flow.db-wal")).map_or(0, |m| m.len())
}

/// It stopped as asked: exited 0 with `flow.db`'s write-ahead log moved
/// into it, both said at once so a failure shows how it ended.
fn stopped_cleanly(status: ExitStatus, data: &Path, err: &str) {
    let left = wal(data);
    assert!(
        status.success() && left == 0,
        "conaryd ended {status}, flow.db-wal holding {left} bytes:\n{err}"
    );
}

/// Waits up to `within` for `repo`'s recovery to be booked in `data`'s
/// mailbox, conaryd alive: the mailbox then.
fn recovery_booked(daemon: &mut Daemon, data: &Path, within: Duration) -> Value {
    let started = Instant::now();
    loop {
        daemon.alive();
        let state = mailbox(data);
        if state["recovery"]["o/r"].is_object() {
            return state;
        }
        assert!(started.elapsed() < within, "no recovery booked: {state}");
        thread::sleep(Duration::from_millis(50));
    }
}

/// conaryd running the flow from `root`'s configuration, its webhook at
/// `listen` and GitHub at `api`, with `extra` arguments.
fn flow(root: &Path, listen: SocketAddr, api: &str, extra: &[&str]) -> Daemon {
    ledger(&root.join("ledger"));
    let config = events_config(root, listen, api);
    Daemon(
        conaryd()
            .arg("--ledger")
            .arg(root.join("ledger"))
            .arg("--socket")
            .arg(root.join("run/conaryd.sock"))
            .arg("--events-config")
            .arg(config)
            .args(extra)
            .spawn()
            .unwrap(),
    )
}

/// The issue's own case: one delivery taken, then SIGTERM. conaryd exits 0,
/// and `flow.db-wal`, which held the delivery and its kick, is empty or
/// gone, both in `flow.db`.
#[test]
fn sigterm_stops_the_flow_with_its_log_moved_into_flow_db() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let data = root.join("data");
    let listen = free();
    // GitHub, down: the pass conaryd starts with fails, and is booked.
    let mut daemon = flow(root, listen, &format!("http://{}", free()), &[]);
    let booked = recovery_booked(&mut daemon, &data, Duration::from_secs(30));
    let (answer, _) = daemon.deliver(listen, "one", json!(null));
    assert!(answer.starts_with("HTTP/1.1 202"), "{answer}");
    let held = wal(&data);
    assert!(
        held > 0,
        "flow.db-wal is empty before the stop: nothing to show"
    );

    send(&daemon, Signal::TERM);
    let (status, err) = ended(&mut daemon, STOP_WITHIN);
    stopped_cleanly(status, &data, &err);
    assert!(err.contains("SIGTERM: stopping"), "{err}");
    assert!(err.ends_with("conaryd: stopped\n"), "{err}");
    // What it took is kept: the delivery's kick, waiting for its recovery.
    let state = mailbox(&data);
    assert_eq!(state["pending"], json!(["o/r"]), "{state}");
    assert_eq!(state["running"], json!([]), "{state}");
    assert_eq!(state["recovery"], booked["recovery"], "{state}");
}

/// GitHub, holding the first request it's sent: the pass conaryd starts
/// with is running while it's held. Dropping what this returns answers it
/// by closing, and refuses any after.
fn holding_github() -> (String, impl FnOnce(), mpsc::Receiver<()>) {
    let github = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}", github.local_addr().unwrap());
    let (asked, heard) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    thread::spawn(move || {
        let (held, _) = github.accept().unwrap();
        asked.send(()).unwrap();
        let _ = released.recv();
        drop((held, github));
    });
    (api, move || drop(release), heard)
}

/// Waits up to 30 seconds for conaryd's pass to reach GitHub, which
/// `asked` hears, conaryd alive.
fn reached(daemon: &mut Daemon, asked: &mpsc::Receiver<()>) {
    let started = Instant::now();
    while asked.recv_timeout(Duration::from_millis(50)).is_err() {
        daemon.alive();
        if started.elapsed() > Duration::from_secs(30) {
            daemon.0.kill().unwrap();
            daemon.0.wait().unwrap();
            panic!("the pass never reached GitHub:\n{}", daemon.log());
        }
    }
}

/// A pass running when SIGTERM comes ends first: conaryd waits for it,
/// books it, and only then exits 0, nothing left running in the mailbox.
#[test]
fn a_pass_running_when_sigterm_comes_ends_before_conaryd_does() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let data = root.join("data");
    let (api, release, asked) = holding_github();
    let mut daemon = flow(root, free(), &api, &[]);
    reached(&mut daemon, &asked);

    send(&daemon, Signal::TERM);
    thread::sleep(Duration::from_millis(500));
    assert!(
        daemon.0.try_wait().unwrap().is_none(),
        "conaryd didn't wait for its pass"
    );
    release();
    let (status, err) = ended(&mut daemon, STOP_WITHIN);
    stopped_cleanly(status, &data, &err);
    let state = mailbox(&data);
    assert_eq!(state["running"], json!([]), "{state}");
    assert_eq!(state["recovery"]["o/r"]["attempts"], 1, "{state}");
}

/// A second signal doesn't wait: conaryd ends by it, its pass cut off, as
/// it would have with no handler.
#[test]
fn a_second_signal_ends_conaryd_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (api, release, asked) = holding_github();
    let mut daemon = flow(root, free(), &api, &[]);
    reached(&mut daemon, &asked);

    send(&daemon, Signal::TERM);
    thread::sleep(Duration::from_millis(200));
    daemon.alive();
    send(&daemon, Signal::INT);
    let (status, err) = ended(&mut daemon, STOP_WITHIN);
    release();
    assert_eq!(
        status.signal(),
        Some(Signal::INT.as_raw()),
        "{status}:\n{err}"
    );
    assert!(err.contains("SIGINT: stopping now"), "{err}");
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

/// conaryd running the gate-reuse lookup from `root`, at `listen`, beside
/// the flow when `flow_at` gives its webhook's address.
fn lookup(root: &Path, listen: SocketAddr, flow_at: Option<SocketAddr>) -> Daemon {
    let config = json!({
        "listen": listen.to_string(),
        "repos": ["o/r"],
        "token_command": "echo token",
        "signer": "example/ci/.github/workflows/gate.yml",
        "api": format!("http://{}", free()),
    });
    std::fs::write(root.join("gate-reuse.json"), config.to_string()).unwrap();
    let args = [
        "--gate-reuse-config",
        root.join("gate-reuse.json").to_str().unwrap(),
        "--index-dir",
        root.join("index").to_str().unwrap(),
    ]
    .map(str::to_owned);
    let mut daemon = match flow_at {
        Some(webhook) => {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            flow(root, webhook, &format!("http://{}", free()), &args)
        }
        None => {
            ledger(&root.join("ledger"));
            Daemon(
                conaryd()
                    .arg("--ledger")
                    .arg(root.join("ledger"))
                    .arg("--socket")
                    .arg(root.join("run/conaryd.sock"))
                    .args(&args)
                    .spawn()
                    .unwrap(),
            )
        }
    };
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
    let mut daemon = lookup(dir.path(), free(), None);
    send(&daemon, Signal::INT);
    let (status, err) = ended(&mut daemon, STOP_WITHIN);
    assert!(status.success(), "conaryd ended {status}:\n{err}");
    assert!(err.contains("SIGINT: stopping"), "{err}");
}

/// The lookup beside the flow: one SIGTERM stops both, and `flow.db`
/// takes its log back.
#[test]
fn sigterm_stops_the_flow_and_the_lookup_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let data = root.join("data");
    let webhook = free();
    let mut daemon = lookup(root, free(), Some(webhook));
    recovery_booked(&mut daemon, &data, Duration::from_secs(30));
    let (answer, _) = daemon.deliver(webhook, "one", json!(null));
    assert!(answer.starts_with("HTTP/1.1 202"), "{answer}");
    assert!(wal(&data) > 0, "flow.db-wal is empty before the stop");
    send(&daemon, Signal::TERM);
    let (status, err) = ended(&mut daemon, STOP_WITHIN);
    stopped_cleanly(status, &data, &err);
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
