//! conaryd's passes read GitHub on condition: what GitHub answered is kept
//! with its ETag in the flow's own cache, and a later pass sends the ETag
//! back and uses the kept body when GitHub says it's current
//! (FieldmouseWorks/Conary#682).
use crate::anchor;
use crate::cache::{Cache, DB, Scope};
use crate::events::{FlowConfig, Queue, Runtime, Work};
use conary_core::log;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

const REPO: &str = "o/r";

/// One call GitHub was asked: its method and path, the ETag it sent back,
/// and the status it was answered with.
#[derive(Debug, Clone)]
struct Asked {
    method: String,
    path: String,
    if_none_match: Option<String>,
    status: u16,
}

/// GitHub over HTTP with one open PR, #7, answering its list and the PR
/// with an ETag each, and a 304 to a read that sends that ETag back.
/// Everything else isn't found.
#[derive(Default)]
struct GitHub {
    asked: Mutex<Vec<Asked>>,
}

impl GitHub {
    fn serve() -> (Arc<Self>, String) {
        let github = Arc::new(Self::default());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let serving = Arc::clone(&github);
        thread::spawn(move || {
            for conn in listener.incoming() {
                let github = Arc::clone(&serving);
                thread::spawn(move || github.answer(conn.unwrap()));
            }
        });
        (github, base)
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }

    fn answer(&self, mut conn: TcpStream) {
        let mut reader = BufReader::new(conn.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let (mut length, mut if_none_match) = (0, None);
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            if header == "\r\n" {
                break;
            }
            let (name, value) = header.split_once(':').unwrap();
            match name.to_lowercase().as_str() {
                "content-length" => length = value.trim().parse().unwrap(),
                "if-none-match" => if_none_match = Some(value.trim().to_owned()),
                _ => {}
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let mut words = line.split(' ');
        let (method, path) = (words.next().unwrap(), words.next().unwrap());
        let pull = json!({
            "number": 7, "state": "open", "title": "t", "body": null,
            "user": {"login": "a", "id": crate::sim::id("a"), "type": "User"}, "labels": [], "draft": false,
            "merged": false, "merged_at": null, "merge_commit_sha": null,
            "base": {"sha": "b", "ref": "main", "repo": null},
            "head": {"sha": "h", "ref": "x", "repo": null},
        });
        let found: Option<(&str, Value)> = match (method, path.split_once('?')) {
            ("GET", Some((p, _))) if p == format!("/repos/{REPO}/pulls") => {
                Some(("\"list\"", json!([pull])))
            }
            ("GET", None) if path == format!("/repos/{REPO}/pulls/7") => Some(("\"p7\"", pull)),
            _ => None,
        };
        let (status, answer) = match found {
            Some((etag, _)) if if_none_match.as_deref() == Some(etag) => (
                304,
                "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".into(),
            ),
            Some((etag, body)) => {
                let body = body.to_string();
                (
                    200,
                    format!(
                        "HTTP/1.1 200 OK\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    ),
                )
            }
            None => (
                404,
                "HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".into(),
            ),
        };
        self.asked.lock().unwrap().push(Asked {
            method: method.into(),
            path: path.into(),
            if_none_match,
            status,
        });
        let _ = conn.write_all(answer.as_bytes());
    }
}

/// conaryd's configuration for [`REPO`], over `base`, its ledger anchored
/// in `ledger` but reading the flow needs no anchor repository for.
fn runtime(root: &std::path::Path, base: &str) -> Runtime {
    std::fs::write(root.join("flow.json"), "{}").unwrap();
    std::fs::write(root.join("policy.json"), "{}").unwrap();
    Runtime {
        listen: "127.0.0.1:0".parse().unwrap(),
        secret_path: root.join("secret"),
        repos: vec![REPO.parse().unwrap()],
        data: root.join("data"),
        flow_config: FlowConfig::One(root.join("flow.json")),
        policy: root.join("policy.json"),
        token_command: crate::tokens::tests::script(root, "echo t"),
        anchor_repo: None,
        worker: root.join("cn"),
        api: base.into(),
    }
}

#[test]
fn a_second_passs_read_of_an_unchanged_pr_sends_if_none_match_and_uses_the_kept_body() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let ledger = root.join("ledger");
    let hub = crate::sim::Hub::new("o/ledger", super::TRUNK);
    anchor::init(&ledger, &log::key_path(&ledger), &hub, "o/ledger").unwrap();
    let (github, base) = GitHub::serve();
    let runtime = runtime(root, &base);
    let queue = Arc::new(Queue::open(&runtime.data).unwrap());
    // Opened once, as conaryd's worker opens it, for every pass.
    let etags = Cache::open_for(None, &runtime.data)
        .unwrap()
        .etags(Scope::Flow);
    let work = Work { repo: REPO.into() };
    let kept = conary_core::Kept::new(&ledger);
    let pr =
        |asked: &Asked| asked.method == "GET" && asked.path == format!("/repos/{REPO}/pulls/7");

    let first = runtime.pass(&kept, &work, &queue, Some(&etags)).unwrap();
    assert!(first.iter().any(|r| r.pr == 7), "{first:?}");
    let asked = github.asked();
    let read = asked.iter().find(|a| pr(a)).expect("the PR was read");
    assert_eq!((read.if_none_match.as_deref(), read.status), (None, 200));

    // The second pass sends back the ETag the PR came with, GitHub answers
    // that it's current, and the pass reads on from the body it kept: the
    // PR's snapshot is asked for after it.
    let second = runtime.pass(&kept, &work, &queue, Some(&etags)).unwrap();
    assert!(second.iter().any(|r| r.pr == 7), "{second:?}");
    let asked = &github.asked()[asked.len()..];
    let reads: Vec<_> = asked.iter().filter(|a| pr(a)).collect();
    assert!(!reads.is_empty(), "the PR wasn't read again: {asked:?}");
    for read in &reads {
        assert_eq!(
            (read.if_none_match.as_deref(), read.status),
            (Some("\"p7\""), 304),
            "{asked:?}"
        );
    }
    let at = asked.iter().position(pr).unwrap();
    assert!(
        asked[at..]
            .iter()
            .any(|a| a.method == "POST" && a.path == "/graphql"),
        "the pass didn't read on from the kept body: {asked:?}"
    );

    // The cache is in the flow's data directory by default, its own, and
    // its alone; nothing of it is beside the ledger.
    let store = runtime.data.join("cache");
    let mode = std::fs::metadata(&store).unwrap().permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o700
    );
    assert!(store.join(DB).is_file());
    let kept = etags.cache().etag_entries(Some(Scope::Flow), 100).unwrap();
    assert!(!kept.is_empty(), "nothing kept in the flow's scope");
    assert!(!ledger.join("cache").exists());
}

/// Where the flow's store can't be made, conaryd's worker starts all the
/// same, with no store: each pass asks every read in full. At 5dd781e the
/// worker didn't start.
#[test]
fn the_worker_runs_with_no_store_when_the_store_cant_be_kept() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let ledger = root.join("ledger");
    let hub = crate::sim::Hub::new("o/ledger", super::TRUNK);
    anchor::init(&ledger, &log::key_path(&ledger), &hub, "o/ledger").unwrap();
    let (github, base) = GitHub::serve();
    let runtime = runtime(root, &base);
    std::fs::create_dir_all(&runtime.data).unwrap();
    // Something else where the cache's directory would be.
    std::fs::write(runtime.data.join("cache"), "not a directory").unwrap();
    let path = root.join("events.json");
    std::fs::write(&path, serde_json::to_vec(&runtime).unwrap()).unwrap();
    let live = crate::events::Live::open(&path).unwrap();
    let queue = Arc::new(Queue::open(&runtime.data).unwrap());
    {
        let queue = Arc::clone(&queue);
        // Runs until the test ends: the worker never stops on its own.
        thread::spawn(move || live.run(&ledger, None, &queue));
    }
    let pr =
        |asked: &Asked| asked.method == "GET" && asked.path == format!("/repos/{REPO}/pulls/7");
    let reads = |at_least: usize| {
        let started = std::time::Instant::now();
        loop {
            let reads: Vec<Asked> = github.asked().into_iter().filter(pr).collect();
            if reads.len() >= at_least {
                return reads;
            }
            assert!(
                started.elapsed() < std::time::Duration::from_secs(30),
                "the worker read the PR {} times, not {at_least}",
                reads.len()
            );
            thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    // Its start kicks the repository once; a second kick, a second pass.
    let first = reads(1).len();
    queue
        .kick(crate::events::Kick {
            repo: REPO.into(),
            pr: None,
        })
        .unwrap();
    let all = reads(first + 1);
    assert!(
        all.iter()
            .all(|a| a.if_none_match.is_none() && a.status == 200),
        "{all:?}"
    );
    assert!(runtime.data.join("cache").is_file());
}

/// Given a cache directory, as conaryd's `--cache-dir` (`CONARY_CACHE_DIR`)
/// gives it, the worker keeps the flow's answers there, tagged as a cache,
/// and nowhere in the data directory, and its later passes ask on condition
/// from it.
#[test]
fn the_worker_keeps_its_cache_in_the_directory_given() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let ledger = root.join("ledger");
    let hub = crate::sim::Hub::new("o/ledger", super::TRUNK);
    anchor::init(&ledger, &log::key_path(&ledger), &hub, "o/ledger").unwrap();
    let (github, base) = GitHub::serve();
    let runtime = runtime(root, &base);
    let path = root.join("events.json");
    std::fs::write(&path, serde_json::to_vec(&runtime).unwrap()).unwrap();
    let live = crate::events::Live::open(&path).unwrap();
    let queue = Arc::new(Queue::open(&runtime.data).unwrap());
    let given = root.join("unbacked").join("conary");
    {
        let (queue, given) = (Arc::clone(&queue), given.clone());
        // Runs until the test ends: the worker never stops on its own.
        thread::spawn(move || live.run(&ledger, Some(&given), &queue));
    }
    let pr =
        |asked: &Asked| asked.method == "GET" && asked.path == format!("/repos/{REPO}/pulls/7");
    let reads = |at_least: usize| {
        let started = std::time::Instant::now();
        loop {
            let reads: Vec<Asked> = github.asked().into_iter().filter(pr).collect();
            if reads.len() >= at_least {
                return reads;
            }
            assert!(
                started.elapsed() < std::time::Duration::from_secs(30),
                "the worker read the PR {} times, not {at_least}",
                reads.len()
            );
            thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    let first = reads(1).len();
    queue
        .kick(crate::events::Kick {
            repo: REPO.into(),
            pr: None,
        })
        .unwrap();
    let all = reads(first + 1);
    assert!(
        all[first..]
            .iter()
            .any(|a| a.if_none_match.as_deref() == Some("\"p7\"") && a.status == 304),
        "{all:?}"
    );
    assert!(given.join(DB).is_file());
    let tag = std::fs::read_to_string(given.join(crate::cache::TAG)).unwrap();
    assert!(tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55\n"));
    assert!(!runtime.data.join("cache").exists());
}
