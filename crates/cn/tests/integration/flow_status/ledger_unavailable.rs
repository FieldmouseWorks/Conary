//! `cn flow status` says why the ledger is unavailable, for the index and
//! the socket each, in its JSON (`ledger_unavailable`, there only when
//! `ledger_source` is `"unavailable"`) and on its `--human` line, and
//! answers from `flow.db` whatever the reason.
//!
//! The binary asks a socket within its fixed 2 s, so it is run only where
//! no peer has to answer in time; a `conaryd` that answers is asked through
//! [`unified::inspect`] with a budget only a hang runs out, the `--human`
//! words being its source's `Display`.
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use conary_core::ledger::Ledger;
use conary_core::op::Repo;
use conary_core::rpc;
use conary_github::events::store::status as unified;
use conary_github::flow::{Data, Record, jobs};
use serde_json::{Value, json};

/// A data directory whose `flow.db` holds records for PRs 3 and 4, and
/// index directories: one with no `ledger-index.db`, one whose
/// `ledger-index.db` isn't ready (an empty file: no schema), and one whose
/// `ledger-index.db` isn't a database at all.
struct Fixture {
    tmp: tempfile::TempDir,
    data: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let repo: Repo = "Owner/Repo".parse().unwrap();
        let store = Data::open(&data, &repo).unwrap();
        store.save(3, &Record::default()).unwrap();
        store.save(4, &Record::default()).unwrap();
        for (dir, db) in [
            ("absent", None),
            ("not-ready", Some(&b""[..])),
            ("garbage", Some(&[0x5a; 4096][..])),
        ] {
            let dir = tmp.path().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(bytes) = db {
                std::fs::write(dir.join(conary_core::index::DB), bytes).unwrap();
            }
        }
        Self { tmp, data }
    }

    fn index(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// A socket path, and a listener bound to it.
    fn socket(&self) -> (PathBuf, UnixListener) {
        let path = self.tmp.path().join("conaryd.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        (path, listener)
    }
}

/// `cn flow status Owner/Repo` on `data`, reading `index`, asking `socket`
/// if given, with nothing from the environment: its JSON and its `--human`
/// text, the two run side by side.
fn status(data: &Path, index: &Path, socket: Option<&Path>) -> (Value, String) {
    let run = |human: bool| -> Child {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cn"));
        if human {
            cmd.arg("--human");
        }
        cmd.args(["flow", "status", "Owner/Repo", "--data"])
            .arg(data)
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
    let (json, human) = (run(false), run(true));
    let [json, human] = [json, human].map(|child| {
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    });
    (
        serde_json::from_slice(&json).unwrap(),
        String::from_utf8(human).unwrap(),
    )
}

/// Asserts status answered from `flow.db` (both PRs, no class) with the
/// ledger unavailable for `why`, and the `--human` line saying `line`.
fn assert_unavailable((json, human): &(Value, String), why: Value, line: &str) {
    assert_eq!(json["ledger_source"], "unavailable", "{json}");
    assert_eq!(json["ledger_unavailable"], why, "{json}");
    let prs: Vec<_> = json["details"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| (d["pr"].clone(), d.get("class").cloned()))
        .collect();
    assert_eq!(prs, [(json!(3), None), (json!(4), None)], "{json}");
    let first = human.lines().next().unwrap();
    assert!(
        first.starts_with("Owner/Repo (") && first.ends_with(&format!(", ledger: {line})")),
        "{human}"
    );
}

/// Serves each connection to `listener` on a thread of its own, answering
/// the `n`th request line on it (from 0) with `answer(n, line)`, or not at
/// all for `None`, and reading on until the connection closes.
fn serve(listener: UnixListener, answer: fn(usize, &str) -> Option<String>) {
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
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
}

/// `conaryd`'s reply to a request when its ledger doesn't load, as
/// [`rpc::answer`] gives it.
fn ledger_failed(line: &str) -> Option<String> {
    rpc::answer(line, |_| {
        Err::<Box<Ledger>, _>("the ledger didn't load".into())
    })
}

/// No index, and no socket given (none in the environment either).
#[test]
fn no_index_and_no_socket_given() {
    let f = Fixture::new();
    assert_unavailable(
        &status(&f.data, &f.index("absent"), None),
        json!({"index": "absent", "socket": "not_given"}),
        "unavailable (index absent; socket not given)",
    );
}

/// An index not ready, and nothing at the socket's path.
#[test]
fn an_index_not_ready_and_a_socket_unreachable() {
    let f = Fixture::new();
    let nothing = f.tmp.path().join("nothing.sock");
    assert_unavailable(
        &status(&f.data, &f.index("not-ready"), Some(&nothing)),
        json!({"index": "not_ready", "socket": "unreachable"}),
        "unavailable (index not ready; socket unreachable)",
    );
}

/// An index that fails to open is an error, never absent; and a socket
/// that fails to connect for any other reason than nothing being there (its
/// path under a regular file) is an error too, saying what failed.
#[test]
fn an_index_that_fails_to_open_and_a_socket_that_fails_to_connect() {
    let f = Fixture::new();
    let file = f.tmp.path().join("a-file");
    std::fs::write(&file, b"").unwrap();
    let index = "ledger index sqlite: file is not a database";
    let socket = "Not a directory (os error 20)";
    assert_unavailable(
        &status(
            &f.data,
            &f.index("garbage"),
            Some(&file.join("conaryd.sock")),
        ),
        json!({"index": {"error": index}, "socket": {"error": socket}}),
        &format!("unavailable (index error: {index}; socket error: {socket})"),
    );
}

/// A `conaryd` taking no connections, its backlog full, refuses them.
#[test]
fn a_socket_whose_backlog_is_full_refuses() {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let f = Fixture::new();
    let path = f.tmp.path().join("conaryd.sock");
    let fd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .unwrap();
    rustix::net::bind(&fd, &SocketAddrUnix::new(&path).unwrap()).unwrap();
    // Room for one connection waiting to be taken: this one, never taken.
    rustix::net::listen(&fd, 0).unwrap();
    let _listener = UnixListener::from(fd);
    let _waiting = std::os::unix::net::UnixStream::connect(&path).unwrap();
    assert_unavailable(
        &status(&f.data, &f.index("absent"), Some(&path)),
        json!({"index": "absent", "socket": "refused"}),
        "unavailable (index absent; socket refused)",
    );
}

/// A `conaryd` that answers PR 3's ask with an error, then never answers
/// PR 4's: the ask that ended the asking is the reason, timed out after
/// [`SOCKET_BUDGET`](unified::SOCKET_BUDGET). (Were the error late, PR 3's
/// ask would time out instead: the reason is the same.)
#[test]
fn the_ask_that_ends_the_asking_is_the_reason() {
    let f = Fixture::new();
    let (path, listener) = f.socket();
    serve(listener, |n, line| {
        (n == 0).then(|| ledger_failed(line)).flatten()
    });
    assert_unavailable(
        &status(&f.data, &f.index("absent"), Some(&path)),
        json!({"index": "absent", "socket": "timed_out"}),
        "unavailable (index absent; socket timed out)",
    );
}

/// A socket given, but no PR with a record to ask it about: not asked, and
/// not connected to.
#[test]
fn a_socket_no_pr_needed_isnt_asked() {
    let f = Fixture::new();
    let (path, listener) = f.socket();
    let empty = f.tmp.path().join("empty-data");
    std::fs::create_dir_all(empty.join("flow/owner/repo")).unwrap();
    let (json, human) = status(&empty, &f.index("absent"), Some(&path));
    assert_eq!(json["ledger_source"], "unavailable", "{json}");
    assert_eq!(
        json["ledger_unavailable"],
        json!({"index": "absent", "socket": "not_asked"})
    );
    assert!(
        human
            .lines()
            .next()
            .unwrap()
            .ends_with(", ledger: unavailable (index absent; socket not asked))"),
        "{human}"
    );
    listener.set_nonblocking(true).unwrap();
    let asked = listener.accept().map(|_| ());
    assert!(
        asked
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock),
        "status connected to a socket it had nothing to ask: {asked:?}"
    );
}

/// Status of PRs 3 and 4 with no index, asking a `conaryd` at `socket` that
/// answers (a budget only a hang runs out): its JSON, and its source's
/// `--human` words.
fn answered(f: &Fixture, socket: &Path) -> (Value, String) {
    let read = unified::inspect(&unified::Query {
        data: &f.data,
        repo: &"Owner/Repo".parse().unwrap(),
        pr: None,
        config: None,
        index_dir: &f.index("absent"),
        socket: Some(unified::Socket {
            path: socket,
            budget: std::time::Duration::from_secs(30),
        }),
        now: jobs::now(),
    })
    .unwrap();
    let human = read.ledger_source.to_string();
    (serde_json::to_value(&read).unwrap(), human)
}

/// Asserts status answered from `flow.db` with the ledger unavailable for
/// `why`, its source saying `words` on the `--human` line.
fn assert_answered_unavailable((json, human): &(Value, String), why: Value, words: &str) {
    assert_eq!(json["ledger_source"], "unavailable", "{json}");
    assert_eq!(json["ledger_unavailable"], why, "{json}");
    let prs: Vec<_> = json["details"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["pr"].clone())
        .collect();
    assert_eq!(prs, [json!(3), json!(4)], "{json}");
    assert_eq!(human, words);
}

/// A `conaryd` that refuses the connection (writing its refusal and closing
/// it, as it does when it serves all it takes) is refused.
#[test]
fn a_socket_that_refuses_the_connection() {
    let f = Fixture::new();
    let (path, listener) = f.socket();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let refusal = rpc::refused("conaryd is serving all it takes");
            let _ = writeln!(&stream.unwrap(), "{refusal}");
        }
    });
    assert_answered_unavailable(
        &answered(&f, &path),
        json!({"index": "absent", "socket": "refused"}),
        "unavailable (index absent; socket refused)",
    );
}

/// A `conaryd` that answers each ask with an error says so: its message.
#[test]
fn a_socket_that_answers_with_errors() {
    let f = Fixture::new();
    let (path, listener) = f.socket();
    serve(listener, |_, line| ledger_failed(line));
    assert_answered_unavailable(
        &answered(&f, &path),
        json!({"index": "absent", "socket": {"error": "the ledger didn't load"}}),
        "unavailable (index absent; socket error: the ledger didn't load)",
    );
}

/// A `conaryd` that answers `"result": null` (no such change in its
/// ledger) answered: the source is the socket, with no reason beside it.
#[test]
fn a_socket_that_answers_no_such_change_is_the_source() {
    /// `conaryd`'s reply from a ledger that holds no change.
    fn no_such_change(_: usize, line: &str) -> Option<String> {
        rpc::answer(line, |_| Ok::<_, String>(Box::new(Ledger::default())))
    }
    // What the daemon says: no such change, the reply's `result` null.
    let asked = r#"{"jsonrpc": "2.0", "id": 1, "method": "change.get", "params": {"repo": "Owner/Repo", "pr": 3}}"#;
    let reply: Value = serde_json::from_str(&no_such_change(0, asked).unwrap()).unwrap();
    assert_eq!(reply.get("result"), Some(&Value::Null), "{reply}");

    let f = Fixture::new();
    let (path, listener) = f.socket();
    serve(listener, no_such_change);
    let (json, human) = answered(&f, &path);
    assert_eq!(json["ledger_source"], "socket", "{json}");
    assert_eq!(json.get("ledger_unavailable"), None, "{json}");
    assert_eq!(human, "socket");
}
