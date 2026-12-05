//! conaryd itself, its flow worker on, while GitHub is unavailable: the pass
//! it starts with fails and is booked for recovery, and a webhook's kick
//! waits for that recovery. The flow serves no ledger socket: that's the
//! plain conaryd's alone.

mod support;

use std::io::Write;
use std::thread;
use std::time::{Duration, Instant};

use conary_core::log;
use serde_json::json;
use support::{Daemon, SECRET, conaryd, events_config, free, ledger, mailbox};

const MARKER: &str = "a-body-marker-that-stays-unlogged";

#[test]
fn a_pass_github_doesnt_answer_is_booked_and_the_flow_binds_no_socket() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    ledger(&root.join("ledger"));
    let data = root.join("data");
    let listen = free();
    // GitHub, down: nothing answers there.
    let config = events_config(root, listen, &format!("http://{}", free()));
    let socket = root.join("run/conaryd.sock");
    let mut daemon = Daemon(
        conaryd()
            .arg("--ledger")
            .arg(root.join("ledger"))
            .arg("--socket")
            .arg(&socket)
            .arg("--events-config")
            .arg(config)
            .spawn()
            .unwrap(),
    );

    // With no webhook yet, the pass conaryd starts with reads every repo,
    // in case a worker answered while it was down. It fails on GitHub, and
    // its repo's recovery is booked.
    let started = Instant::now();
    let state = |daemon: &mut Daemon| {
        daemon.alive();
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

    let (answer, signed) = daemon.deliver(listen, "one", json!(MARKER));
    assert!(answer.starts_with("HTTP/1.1 202"), "{answer}");

    // Its kick waits for the recovery, which stays as it was.
    let held = state(&mut daemon);
    assert_eq!(held["pending"], json!(["o/r"]), "{held}");
    assert_eq!(held["recovery"]["o/r"], recovery);

    // The socket it was given is the plain conaryd's: the flow binds none,
    // nor takes its lock.
    thread::sleep(Duration::from_millis(200));
    daemon.alive();
    assert!(!socket.exists());
    assert!(!root.join("run/conaryd.sock.lock").exists());

    daemon.0.kill().unwrap();
    daemon.0.wait().unwrap();
    let err = daemon.log();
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
    let config = events_config(root, free(), &format!("http://{}", free()));
    let socket = root.join("run/conaryd.sock");
    let mut daemon = Daemon(
        conaryd()
            .arg("--ledger")
            .arg(&ledger_dir)
            .arg("--socket")
            .arg(&socket)
            .arg("--events-config")
            .arg(config)
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    loop {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            panic!("conaryd didn't start ({status}):\n{}", daemon.log());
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
