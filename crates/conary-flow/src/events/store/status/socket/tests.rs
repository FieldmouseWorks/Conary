use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use super::*;
use SocketUnavailable::{Error, Refused, TimedOut, Unreachable};

/// A short budget, for a test whose asks go unanswered: quick to run out.
const BUDGET: Duration = Duration::from_millis(200);

/// A test's bound on a hang, never a measure of speed; also the budget of
/// an ask a test expects answered, so only a hang runs it out.
const HANG: Duration = Duration::from_secs(30);

fn socket() -> (tempfile::TempDir, PathBuf, UnixListener) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conaryd.sock");
    let listener = UnixListener::bind(&path).unwrap();
    (dir, path, listener)
}

/// Asks `conaryd` at `path` for each of `prs` in turn on one [`Daemon`]
/// with `budget` an ask, on a thread, and whether each ask was answered
/// (`Ok`) and with a change (`Ok(true)`), or why not; panics if the asking
/// hasn't ended within [`HANG`] of the last budget.
fn ask(path: &Path, prs: &[u64], budget: Duration) -> Vec<Result<bool, SocketUnavailable>> {
    let hung = budget * prs.len() as u32 + HANG;
    let (path, prs) = (path.to_owned(), prs.to_owned());
    let (done, asked) = mpsc::channel();
    std::thread::spawn(move || {
        let repo: Repo = "Owner/Repo".parse().unwrap();
        let mut daemon = Daemon::new(&path, budget);
        let answers = prs
            .iter()
            .map(|pr| daemon.change(&repo, *pr).map(|c| c.is_some()))
            .collect::<Vec<_>>();
        drop(daemon);
        done.send(answers).unwrap();
    });
    asked
        .recv_timeout(hung)
        .expect("the asking outlasted its budget: a stalled daemon hung it")
}

/// The request lines a connection carried, read to its end.
fn requests(stream: UnixStream) -> Vec<Value> {
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(HANG)).unwrap();
    BufReader::new(stream)
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect()
}

/// No connection is waiting at `listener`.
fn no_other_connection(listener: &UnixListener) {
    listener.set_nonblocking(true).unwrap();
    let again = listener.accept().map(|_| ());
    assert!(
        again
            .as_ref()
            .is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock),
        "another connection: {again:?}"
    );
}

/// A daemon that takes the connection and never answers (busy, or stalled)
/// costs the first ask its budget and ends the asking, timed out: the next
/// PR isn't asked, on that connection or a new one.
#[test]
fn a_daemon_that_never_answers_costs_one_budget_on_one_connection() {
    let (_dir, path, listener) = socket();
    // Nothing accepts while the asking goes on: the connection waits in the
    // listener's backlog, its request unread, as behind a daemon that's busy.
    assert_eq!(ask(&path, &[3, 4], BUDGET), [Err(TimedOut), Err(TimedOut)]);

    listener.set_nonblocking(true).unwrap();
    let (stream, _) = listener.accept().unwrap();
    let asked = requests(stream);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0]["method"], "change.get");
    assert_eq!(asked[0]["params"]["pr"], 3);
    no_other_connection(&listener);
}

/// A reply that comes a byte at a time and never ends runs out at the ask's
/// deadline: no one read's wait is ever long enough to time out alone.
#[test]
fn a_reply_that_never_ends_runs_out_by_the_deadline() {
    let (_dir, path, listener) = socket();
    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        // Until the asker hangs up.
        while stream.write_all(b" ").is_ok() {
            std::thread::sleep(BUDGET / 8);
        }
    });
    assert_eq!(ask(&path, &[3], BUDGET), [Err(TimedOut)]);
    peer.join().unwrap();
}

/// Asks share one connection, each reply read by its id; an error answers
/// only its own ask, while a line that answers no request (`conaryd`
/// refusing the connection) ends the asking, refused.
#[test]
fn asks_share_one_connection_until_a_line_answers_none_of_them() {
    let (_dir, path, listener) = socket();
    let peer = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut out = stream.try_clone().unwrap();
        let mut asked = Vec::new();
        for line in BufReader::new(stream).lines() {
            let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
            let id = &request["id"];
            let reply = match asked.len() {
                0 => serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "busy"}}).to_string(),
                1 => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": null}).to_string(),
                _ => conary_core::rpc::refused("conaryd can't take another connection"),
            };
            writeln!(out, "{reply}").unwrap();
            asked.push(request);
        }
        (asked, listener)
    });
    assert_eq!(
        ask(&path, &[3, 4, 5, 6], HANG),
        [
            Err(Error("busy".into())),
            Ok(false),
            Err(Refused),
            Err(Refused)
        ]
    );
    let (asked, listener) = peer.join().unwrap();
    no_other_connection(&listener);
    let ids: Vec<_> = asked.iter().map(|r| r["id"].clone()).collect();
    let prs: Vec<_> = asked.iter().map(|r| r["params"]["pr"].clone()).collect();
    assert_eq!(ids, [1, 2, 3]);
    assert_eq!(prs, [3, 4, 5]);
}

/// A daemon taking no more connections, its backlog full, answers nothing,
/// refused, and no ask waits for room in it.
#[test]
fn a_daemon_whose_backlog_is_full_answers_nothing() {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conaryd.sock");
    let fd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .unwrap();
    rustix::net::bind(&fd, &SocketAddrUnix::new(&path).unwrap()).unwrap();
    // Room for one connection waiting to be accepted: this one, never
    // accepted.
    rustix::net::listen(&fd, 0).unwrap();
    let _listener = UnixListener::from(fd);
    let _waiting = UnixStream::connect(&path).unwrap();
    assert_eq!(ask(&path, &[3, 4], BUDGET), [Err(Refused), Err(Refused)]);
}

/// No daemon at the path, or none listening on the socket file one left
/// behind: every ask goes unanswered, unreachable, at once.
#[test]
fn no_daemon_answers_nothing() {
    let (dir, path, listener) = socket();
    drop(listener);
    assert!(path.exists(), "the socket file stays behind its listener");
    assert_eq!(
        ask(&path, &[3, 4], BUDGET),
        [Err(Unreachable), Err(Unreachable)]
    );
    assert_eq!(
        ask(&dir.path().join("none.sock"), &[3, 4], BUDGET),
        [Err(Unreachable), Err(Unreachable)]
    );
}

/// A request, as [`Daemon`] writes it.
fn request() -> Value {
    serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "change.get", "params": {}})
}

/// `conaryd` refuses a connection by writing its refusal and closing it,
/// which may come before the request is written or after: either way the
/// ask is refused, its refusal read even where the write fails.
#[test]
fn a_refusal_is_read_whether_or_not_the_request_was_written_first() {
    let refusal = conary_core::rpc::refused("conaryd is serving all it takes");

    // The refusal written, the connection left open: the request is written.
    let (ours, theirs) = UnixStream::pair().unwrap();
    writeln!(&theirs, "{refusal}").unwrap();
    let mut reader = BufReader::new(ours);
    let deadline = Instant::now() + HANG;
    assert_eq!(
        exchange(&mut reader, &request(), deadline).err(),
        Some(Refused)
    );
    drop(reader);
    assert_eq!(requests(theirs), [request()]);

    // The refusal written and the connection closed before the request is:
    // the write fails, and the refusal is still read.
    let (ours, theirs) = UnixStream::pair().unwrap();
    writeln!(&theirs, "{refusal}").unwrap();
    drop(theirs);
    let unwritten = (&ours).write_all(b"x");
    assert!(
        unwritten
            .as_ref()
            .is_err_and(|e| e.kind() == io::ErrorKind::BrokenPipe),
        "a write to a closed connection: {unwritten:?}"
    );
    let mut reader = BufReader::new(ours);
    assert_eq!(
        exchange(&mut reader, &request(), deadline).err(),
        Some(Refused)
    );

    // Closed with nothing written: the failed write is the reason.
    let (ours, theirs) = UnixStream::pair().unwrap();
    drop(theirs);
    let mut reader = BufReader::new(ours);
    assert!(
        matches!(exchange(&mut reader, &request(), deadline), Err(Error(e)) if e.contains("Broken pipe")),
    );
}

/// A peer that answers the ask with what isn't its reply, or not at all,
/// says so: a line that doesn't read as a reply, one that answers another
/// request, or the connection closed unanswered. Each ends the asking.
#[test]
fn a_reply_that_isnt_one_says_what_it_was() {
    let cases = [
        ("not json", "a reply that doesn't read"),
        (
            r#"{"jsonrpc": "2.0", "id": 7, "result": null}"#,
            "a line that doesn't answer the request",
        ),
        ("", "conaryd closed the connection unanswered"),
    ];
    for (line, why) in cases {
        let (_dir, path, listener) = socket();
        let peer = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut asked = String::new();
            BufReader::new(&stream).read_line(&mut asked).unwrap();
            if !line.is_empty() {
                writeln!(&stream, "{line}").unwrap();
            }
            listener
        });
        let answers = ask(&path, &[3, 4], HANG);
        let listener = peer.join().unwrap();
        no_other_connection(&listener);
        assert!(
            matches!(&answers[..], [Err(Error(a)), Err(Error(b))] if a.starts_with(why) && a == b),
            "{line:?}: {answers:?}"
        );
    }
}

/// A reply that answers the ask with neither a result nor an error, or
/// with a change that doesn't read, ends that ask alone, saying so.
#[test]
fn a_reply_without_a_change_that_reads_ends_its_ask_alone() {
    let (_dir, path, listener) = socket();
    let peer = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut out = stream.try_clone().unwrap();
        for (n, line) in BufReader::new(stream).lines().enumerate() {
            let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
            let id = &request["id"];
            let reply = match n {
                0 => serde_json::json!({"jsonrpc": "2.0", "id": id}),
                1 => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"current": 5}}),
                _ => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": null}),
            };
            writeln!(out, "{reply}").unwrap();
        }
    });
    let answers = ask(&path, &[3, 4, 5], HANG);
    peer.join().unwrap();
    assert!(
        matches!(
            &answers[..],
            [Err(Error(none)), Err(Error(unread)), Ok(false)]
                if none == "a reply with neither a result nor an error"
                    && unread.starts_with("a change that doesn't read")
        ),
        "{answers:?}"
    );
}
