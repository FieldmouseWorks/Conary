//! GitHub's API on localhost for `cn`'s tests: the ledger's anchor refs and
//! commits as `cn` moves them, each repo's PR list as a test says, and the
//! list's ETag, answered 304 when it's sent back, each such ask counted.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

pub const ANCHOR: &str = "FieldmouseWorks/ledger";

/// How a repo's PR list answers.
#[derive(Clone, Copy)]
pub enum Pulls {
    /// With no PRs.
    Empty,
    /// 503: GitHub unavailable.
    Unavailable,
    /// 404: refused, which asking again won't change.
    Missing,
    /// With no PRs, and GitHub unavailable for every read of a ref after.
    ThenDown,
}

/// GitHub's refs and their commits, as the ledger's anchor moves them, and
/// each repo's PR list.
#[derive(Default)]
pub struct State {
    refs: HashMap<String, String>,
    commits: HashMap<String, Value>,
    made: usize,
    pulls: HashMap<String, Pulls>,
    /// Refs can't be read: GitHub went down.
    down: bool,
    /// Asks that sent an ETag back (`If-None-Match`).
    pub conditional: usize,
}

/// Serves GitHub's API on localhost until the test ends; its root URL.
pub fn github(pulls: &[(&str, Pulls)]) -> String {
    github_with(pulls).0
}

/// [`github`], and its state, for a test to read what was asked.
pub fn github_with(pulls: &[(&str, Pulls)]) -> (String, Arc<Mutex<State>>) {
    let state = Arc::new(Mutex::new(State {
        pulls: pulls.iter().map(|(r, p)| (r.to_string(), *p)).collect(),
        ..State::default()
    }));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let serving = Arc::clone(&state);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let state = Arc::clone(&serving);
            std::thread::spawn(move || serve(stream.unwrap(), &state));
        }
    });
    (url, state)
}

fn serve(stream: TcpStream, state: &Mutex<State>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    let (mut length, mut sent) = (0, None);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            } else if name.eq_ignore_ascii_case("if-none-match") {
                sent = Some(value.trim().to_owned());
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let mut words = first.split_whitespace();
    let (method, path) = (words.next().unwrap(), words.next().unwrap());
    let mut state = state.lock().unwrap();
    if sent.is_some() {
        state.conditional += 1;
    }
    let (status, answer) = answer(&mut state, method, path, &body);
    drop(state);
    let mut stream = stream;
    // A PR list says its ETag, and it's current when sent back: it never
    // changes here.
    let listed = method == "GET" && status == 200 && path.contains("/pulls");
    let etag = format!("\"{}\"", path.split('?').next().unwrap());
    if listed && sent.as_deref() == Some(etag.as_str()) {
        write!(stream, "HTTP/1.1 304 X\r\nconnection: close\r\n\r\n").unwrap();
        return;
    }
    let tagged = if listed {
        format!("etag: {etag}\r\n")
    } else {
        String::new()
    };
    let text = answer.to_string();
    write!(
        stream,
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{tagged}content-length: {}\r\nconnection: close\r\n\r\n{text}",
        text.len()
    )
    .unwrap();
}

fn answer(state: &mut State, method: &str, path: &str, body: &Value) -> (u16, Value) {
    let missing = (404, json!({"message": "Not Found"}));
    let (path, _) = path.split_once('?').unwrap_or((path, ""));
    let rest = path.strip_prefix("/repos/").unwrap();
    let parts: Vec<&str> = rest.splitn(3, '/').collect();
    let (repo, rest) = (format!("{}/{}", parts[0], parts[1]), parts[2]);
    let commit = |state: &State, sha: &str| state.commits.get(sha).cloned();
    match (method, rest) {
        ("GET", "pulls") => match state.pulls.get(&repo) {
            Some(Pulls::Empty) => (200, json!([])),
            Some(Pulls::ThenDown) => {
                state.down = true;
                (200, json!([]))
            }
            Some(Pulls::Unavailable) => (503, json!({"message": "Service Unavailable"})),
            Some(Pulls::Missing) | None => missing,
        },
        ("GET", r) if r.starts_with("git/ref/") && state.down => {
            (503, json!({"message": "Service Unavailable"}))
        }
        ("GET", r) if r.starts_with("git/ref/") => {
            let name = format!("refs/{}", &r["git/ref/".len()..]);
            match state.refs.get(&format!("{repo} {name}")) {
                Some(sha) => (200, json!({"ref": name, "object": {"sha": sha}})),
                None => missing,
            }
        }
        ("GET", r) if r.starts_with("git/commits/") => {
            commit(state, &r["git/commits/".len()..]).map_or(missing, |c| (200, c))
        }
        ("POST", "git/trees") => (201, json!({"sha": "e".repeat(40)})),
        ("POST", "git/commits") => {
            state.made += 1;
            let sha = format!("{:040x}", state.made);
            let parents: Vec<Value> = body["parents"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| json!({"sha": p}))
                .collect();
            let c = json!({"sha": sha, "message": body["message"], "parents": parents, "tree": {"sha": body["tree"]}});
            state.commits.insert(sha.clone(), c);
            (201, json!({"sha": sha}))
        }
        ("POST", "git/refs") => {
            let name = body["ref"].as_str().unwrap();
            let sha = body["sha"].as_str().unwrap();
            state.refs.insert(format!("{repo} {name}"), sha.into());
            (201, json!({"ref": name, "object": {"sha": sha}}))
        }
        ("PATCH", r) if r.starts_with("git/refs/") => {
            let name = format!("refs/{}", &r["git/refs/".len()..]);
            let sha = body["sha"].as_str().unwrap();
            state.refs.insert(format!("{repo} {name}"), sha.into());
            (200, json!({"ref": name, "object": {"sha": sha}}))
        }
        _ => missing,
    }
}

pub fn cn(ledger: &Path, url: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(args)
        .env_clear()
        .env("CONARY_LEDGER", ledger)
        .env("GITHUB_API_URL", url)
        .env("CONARY_ANCHOR_REPO", ANCHOR)
        .env("CONARY_REVIEWERS", "fieldmouse-steward:1")
        .env("CONARY_OWN_CONTEXTS", "review-settled")
        .env("GH_TOKEN", "a token")
        .output()
        .unwrap()
}

/// A ledger set up against GitHub at `url`.
pub fn ledger(url: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let init = cn(dir.path(), url, &["init"]);
    assert!(init.status.success(), "{init:?}");
    dir
}
