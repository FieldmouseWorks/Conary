//! GitHub over HTTP, for conaryd's worker driven through the real API: each
//! call answered as the test says, or as GitHub would, the ledger's anchor
//! repository's refs and commits kept as written.
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

/// The repository the ledger is anchored in.
pub(super) const ANCHOR: &str = "o/ledger";

/// How a call is answered.
pub(super) enum Answer {
    /// As GitHub would: the anchor's refs and commits, and nothing else
    /// found.
    GitHub,
    /// Held until the client gives up on it.
    Hang,
    /// This status, these headers and this body.
    Reply {
        status: &'static str,
        headers: Vec<(&'static str, String)>,
        body: Value,
    },
}

impl Answer {
    pub(super) fn ok(body: Value) -> Self {
        Self::Reply {
            status: "200 OK",
            headers: vec![],
            body,
        }
    }
}

type Route = Box<dyn Fn(&str, &str) -> Answer + Send + Sync>;

pub(super) struct GitHub {
    refs: Mutex<BTreeMap<String, String>>,
    commits: Mutex<Vec<(String, Vec<String>)>>,
    /// Calls held open now, the client still waiting.
    hanging: Mutex<usize>,
    /// Every call asked, `METHOD /path?query`, in the order it came.
    pub(super) asked: Mutex<Vec<String>>,
    route: Route,
}

impl GitHub {
    /// Serves on a port of its own, each call as `route(method, path)`
    /// answers.
    pub(super) fn serve(
        route: impl Fn(&str, &str) -> Answer + Send + Sync + 'static,
    ) -> (Arc<Self>, String) {
        let github = Arc::new(Self {
            refs: Mutex::default(),
            commits: Mutex::default(),
            hanging: Mutex::default(),
            asked: Mutex::default(),
            route: Box::new(route),
        });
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

    pub(super) fn hanging(&self) -> usize {
        *self.hanging.lock().unwrap()
    }

    pub(super) fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    fn answer(&self, mut conn: TcpStream) {
        let mut reader = BufReader::new(conn.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut length = 0;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            if header == "\r\n" {
                break;
            }
            if let Some(n) = header.to_lowercase().strip_prefix("content-length:") {
                length = n.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let mut words = line.split(' ');
        let (method, path) = (words.next().unwrap(), words.next().unwrap());
        self.asked.lock().unwrap().push(format!("{method} {path}"));
        let (status, headers, body) = match (self.route)(method, path) {
            Answer::GitHub => {
                let bare = path.split_once('?').map_or(path, |(p, _)| p);
                let (status, body) = match bare.strip_prefix(&format!("/repos/{ANCHOR}/git/")) {
                    Some(git) => {
                        let body: Value = serde_json::from_slice(&body).unwrap_or_default();
                        self.git(method, git, &body)
                    }
                    None => ("404 Not Found", json!({})),
                };
                (status, vec![], body.to_string())
            }
            Answer::Hang => {
                *self.hanging.lock().unwrap() += 1;
                let _ = reader.read(&mut [0; 1]);
                *self.hanging.lock().unwrap() -= 1;
                return;
            }
            Answer::Reply {
                status,
                headers,
                body,
            } => (status, headers, body.to_string()),
        };
        let headers: String = headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect();
        let _ = write!(
            conn,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }

    /// The anchor repository's refs and commits.
    fn git(&self, method: &str, git: &str, body: &Value) -> (&'static str, Value) {
        let mut refs = self.refs.lock().unwrap();
        let mut commits = self.commits.lock().unwrap();
        let commit = |sha: &str, commits: &[(String, Vec<String>)]| {
            let (message, parents) = &commits[sha.parse::<usize>().unwrap()];
            json!({
                "sha": sha,
                "message": message,
                "parents": parents.iter().map(|p| json!({"sha": p})).collect::<Vec<_>>(),
            })
        };
        match (method, git.split_once('/').unwrap_or((git, ""))) {
            ("GET", ("ref", name)) => match refs.get(&format!("refs/{name}")) {
                Some(sha) => ("200 OK", json!({"object": {"sha": sha}})),
                None => ("404 Not Found", json!({})),
            },
            ("GET", ("commits", sha)) => ("200 OK", commit(sha, &commits)),
            ("POST", ("trees", "")) => ("201 Created", json!({"sha": "tree"})),
            ("POST", ("commits", "")) => {
                let parents = body["parents"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| p.as_str().unwrap().to_owned())
                    .collect();
                let message = body["message"].as_str().unwrap().to_owned();
                commits.push((message, parents));
                (
                    "201 Created",
                    commit(&(commits.len() - 1).to_string(), &commits),
                )
            }
            ("POST", ("refs", "")) => {
                let name = body["ref"].as_str().unwrap().to_owned();
                refs.insert(name, body["sha"].as_str().unwrap().to_owned());
                ("201 Created", json!({}))
            }
            ("PATCH", ("refs", name)) => {
                refs.insert(
                    format!("refs/{name}"),
                    body["sha"].as_str().unwrap().to_owned(),
                );
                ("200 OK", json!({}))
            }
            _ => ("404 Not Found", json!({})),
        }
    }
}
