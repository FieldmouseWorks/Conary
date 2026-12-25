//! End-to-end integration tests for stateless `cn undo --since-green` against a
//! local mock GitHub REST API. All tests invoke the compiled `cn` binary over
//! HTTP so they compile cleanly on base and prove negative failure before
//! `--since-green` existed.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

const REPO: &str = "FieldmouseWorks/Conary";

#[derive(Default)]
struct MockState {
    default_branch: String,
    refs: HashMap<String, String>,
    trees: HashMap<String, String>,
    commits: HashMap<String, (Vec<String>, String)>,
    check_runs: HashMap<String, Vec<Value>>,
    statuses: HashMap<String, Vec<Value>>,
    commit_pulls: HashMap<String, Vec<u64>>,
    pulls: HashMap<u64, Value>,
    pulls_from: HashMap<String, Vec<u64>>,
    move_trunk_on_create: Option<String>,
    delete_trunk_on_create: bool,
    merge_status: Option<u16>,
    merge_tree: Option<String>,
    fail_with_503: bool,
    next_pr: u64,
    next_commit: u64,
    opened: Vec<(String, String, String)>,
}

impl MockState {
    fn new() -> Self {
        Self {
            default_branch: "main".into(),
            next_pr: 100,
            next_commit: 1,
            ..Self::default()
        }
    }

    fn add_commit(&mut self, sha: &str, tree: &str, parent: Option<&str>, message: &str) {
        let parents = parent.map(|p| vec![p.to_owned()]).unwrap_or_default();
        self.add_commit_parents(sha, tree, parents, message);
    }

    fn add_commit_parents(&mut self, sha: &str, tree: &str, parents: Vec<String>, message: &str) {
        self.trees.insert(sha.to_owned(), tree.to_owned());
        self.commits
            .insert(sha.to_owned(), (parents, message.to_owned()));
    }

    fn set_branch(&mut self, branch: &str, sha: &str) {
        self.refs.insert(branch.to_owned(), sha.to_owned());
    }

    fn add_check(
        &mut self,
        sha: &str,
        id: u64,
        name: &str,
        status: &str,
        conclusion: Option<&str>,
        slug: &str,
    ) {
        self.check_runs
            .entry(sha.to_owned())
            .or_default()
            .push(json!({
                "id": id,
                "name": name,
                "status": status,
                "conclusion": conclusion,
                "check_suite": {"id": 1},
                "app": {"slug": slug},
            }));
    }

    fn add_status(&mut self, sha: &str, context: &str, state: &str) {
        self.statuses
            .entry(sha.to_owned())
            .or_default()
            .push(json!({
                "context": context,
                "state": state,
            }));
    }

    fn add_pr(&mut self, number: u64, head: &str, base: &str, state: &str, merged: bool) {
        self.pulls.insert(
            number,
            json!({
                "number": number,
                "state": state,
                "title": format!("PR #{number}"),
                "body": "",
                "user": {"login": "bot", "id": 1, "type": "Bot"},
                "merged": merged,
                "merged_at": merged.then_some("2026-12-24T00:00:00Z"),
                "base": {
                    "ref": base,
                    "sha": hex('0'),
                    "repo": {"full_name": REPO, "default_branch": self.default_branch},
                },
                "head": {
                    "ref": head,
                    "sha": hex('9'),
                    "repo": {"full_name": REPO, "default_branch": self.default_branch},
                },
                "labels": [],
            }),
        );
    }
}

fn hex(ch: char) -> String {
    std::iter::repeat_n(ch, 40).collect()
}

fn start_server(state: MockState) -> (String, Arc<Mutex<MockState>>) {
    let shared = Arc::new(Mutex::new(state));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let serving = Arc::clone(&shared);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let st = Arc::clone(&serving);
            std::thread::spawn(move || handle(stream, &st));
        }
    });
    (url, shared)
}

fn handle(mut stream: TcpStream, state: &Mutex<MockState>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).unwrap();
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("");
    let (path, query) = raw_path.split_once('?').unwrap_or((raw_path, ""));
    let prefix = format!("/repos/{REPO}");
    let rel = path.strip_prefix(&prefix).unwrap_or("");

    let (status, payload): (u16, String) = {
        let mut st = state.lock().unwrap();
        if st.fail_with_503 {
            (503, json!({"message": "Service Unavailable"}).to_string())
        } else {
            match (method, rel) {
                ("GET", "") => (
                    200,
                    json!({"default_branch": st.default_branch}).to_string(),
                ),
                ("GET", r) if r.starts_with("/git/ref/heads/") => {
                    let branch = &r["/git/ref/heads/".len()..];
                    match st.refs.get(branch) {
                        Some(sha) => (200, json!({"object": {"sha": sha}}).to_string()),
                        None => (404, json!({"message": "Not Found"}).to_string()),
                    }
                }
                ("GET", r) if r.starts_with("/git/commits/") => {
                    let sha = &r["/git/commits/".len()..];
                    match st.trees.get(sha) {
                        Some(tree) => (200, json!({"tree": {"sha": tree}}).to_string()),
                        None => (404, json!({"message": "Not Found"}).to_string()),
                    }
                }
                ("GET", r) if r.starts_with("/commits/") && r.ends_with("/check-runs") => {
                    let sha = &r["/commits/".len()..r.len() - "/check-runs".len()];
                    let runs = st.check_runs.get(sha).cloned().unwrap_or_default();
                    (
                        200,
                        json!({"total_count": runs.len(), "check_runs": runs}).to_string(),
                    )
                }
                ("GET", r) if r.starts_with("/commits/") && r.ends_with("/statuses") => {
                    let sha = &r["/commits/".len()..r.len() - "/statuses".len()];
                    let list = st.statuses.get(sha).cloned().unwrap_or_default();
                    (200, Value::Array(list).to_string())
                }
                ("GET", r) if r.starts_with("/commits/") && r.ends_with("/pulls") => {
                    let sha = &r["/commits/".len()..r.len() - "/pulls".len()];
                    let nums: Vec<Value> = st
                        .commit_pulls
                        .get(sha)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|n| json!({"number": n}))
                        .collect();
                    (200, Value::Array(nums).to_string())
                }
                ("GET", r) if r.starts_with("/commits/") => {
                    let sha = &r["/commits/".len()..];
                    match st.commits.get(sha) {
                        Some((parent_list, msg)) => {
                            let parents: Vec<Value> =
                                parent_list.iter().map(|p| json!({"sha": p})).collect();
                            (
                                200,
                                json!({
                                    "sha": sha,
                                    "parents": parents,
                                    "commit": {"message": msg},
                                })
                                .to_string(),
                            )
                        }
                        None => (404, json!({"message": "Not Found"}).to_string()),
                    }
                }
                ("GET", "/pulls") => {
                    let head_param = query
                        .split('&')
                        .find_map(|kv| kv.strip_prefix("head="))
                        .unwrap_or("");
                    let branch = head_param
                        .split_once(':')
                        .map(|(_, b)| b)
                        .unwrap_or(head_param);
                    let nums: Vec<Value> = st
                        .pulls_from
                        .get(branch)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|n| json!({"number": n}))
                        .collect();
                    (200, Value::Array(nums).to_string())
                }
                ("GET", r) if r.starts_with("/pulls/") => {
                    let num: u64 = r["/pulls/".len()..].parse().unwrap_or(0);
                    match st.pulls.get(&num) {
                        Some(pr) => (200, pr.to_string()),
                        None => (404, json!({"message": "Not Found"}).to_string()),
                    }
                }
                ("POST", "/git/commits") => {
                    let req: Value = serde_json::from_slice(&body).unwrap();
                    let tree = req["tree"].as_str().unwrap().to_owned();
                    let parent = req["parents"][0].as_str().unwrap().to_owned();
                    let msg = req["message"].as_str().unwrap().to_owned();
                    let new_sha = format!("{:040x}", st.next_commit + 0x1000);
                    st.next_commit += 1;
                    st.add_commit(&new_sha, &tree, Some(&parent), &msg);
                    (201, json!({"sha": new_sha}).to_string())
                }
                ("POST", "/git/refs") => {
                    let req: Value = serde_json::from_slice(&body).unwrap();
                    let ref_name = req["ref"].as_str().unwrap();
                    let branch = ref_name.strip_prefix("refs/heads/").unwrap_or(ref_name);
                    let sha = req["sha"].as_str().unwrap().to_owned();
                    st.refs.insert(branch.to_owned(), sha);
                    if let Some(moved) = st.move_trunk_on_create.take() {
                        let def = st.default_branch.clone();
                        st.refs.insert(def, moved);
                    }
                    if st.delete_trunk_on_create {
                        let def = st.default_branch.clone();
                        st.refs.remove(&def);
                    }
                    (201, "{}".to_owned())
                }
                ("POST", "/merges") => match st.merge_status.take().unwrap_or(204) {
                    409 => (409, json!({"message": "Merge conflict"}).to_string()),
                    204 => (204, String::new()),
                    _ => {
                        let tree = st.merge_tree.take().unwrap_or_else(|| hex('f'));
                        (
                            201,
                            json!({"sha": hex('e'), "commit": {"tree": {"sha": tree}}}).to_string(),
                        )
                    }
                },
                ("POST", "/pulls") => {
                    let req: Value = serde_json::from_slice(&body).unwrap();
                    let head = req["head"].as_str().unwrap().to_owned();
                    let base = req["base"].as_str().unwrap().to_owned();
                    let title = req["title"].as_str().unwrap().to_owned();
                    let pr_body = req["body"].as_str().unwrap().to_owned();
                    let num = st.next_pr;
                    st.next_pr += 1;
                    st.add_pr(num, &head, &base, "open", false);
                    st.pulls_from.entry(head.clone()).or_default().push(num);
                    st.opened.push((head, title, pr_body));
                    (201, json!({"number": num}).to_string())
                }
                _ => (
                    404,
                    json!({"message": format!("unhandled {method} {raw_path}")}).to_string(),
                ),
            }
        }
    };

    let reason = match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Error",
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(resp.as_bytes());
}

fn run_cn(api: &str, extra: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cn"));
    cmd.env("GH_TOKEN", "test-token")
        .env_remove("GITHUB_TOKEN")
        .env_remove("CONARY_TOKEN_COMMAND")
        .env_remove("CONARY_ANCHOR_REPO")
        .env_remove("CONARY_LEDGER")
        .args(["undo", "--since-green", "--repo", REPO, "--api", api])
        .args(extra);
    cmd.output().unwrap()
}

#[test]
fn undo_since_green_opens_idempotent_rollback_pr_restoring_last_green_tree() {
    let mut st = MockState::new();
    let (c_green, c_mid, c_red) = (hex('1'), hex('2'), hex('3'));
    let (t_green, t_mid, t_red) = (hex('a'), hex('b'), hex('c'));
    st.add_commit(&c_green, &t_green, None, "core: green baseline");
    st.add_commit(&c_mid, &t_mid, Some(&c_green), "api: mid commit");
    st.add_commit(&c_red, &t_red, Some(&c_mid), "api: breaks build");
    st.set_branch("main", &c_red);
    st.add_check(
        &c_green,
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(&c_mid, 2, "cargo", "in_progress", None, "github-actions");
    st.add_check(
        &c_red,
        3,
        "cargo",
        "completed",
        Some("failure"),
        "github-actions",
    );
    st.add_pr(10, "feat/mid", "main", "closed", true);
    st.add_pr(11, "feat/red", "main", "closed", true);
    st.commit_pulls.insert(c_mid.clone(), vec![10]);
    st.commit_pulls.insert(c_red.clone(), vec![11]);

    let (api, shared) = start_server(st);
    let dir = tempfile::tempdir().unwrap();
    let md_path = dir.path().join("summary.md");
    let out = run_cn(
        &api,
        &[
            "--reason",
            "cargo CI failed on main: https://example.invalid/run/1",
            "--markdown-out",
            md_path.to_str().unwrap(),
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["status"], "opened");
    assert_eq!(json["pr"], 100);
    assert_eq!(json["trunk"], c_red);
    assert_eq!(json["green"], c_green);
    assert_eq!(json["green_tree"], t_green);
    assert_eq!(json["prs"], json!([10, 11]));
    assert_eq!(json["conflicts"], false);
    let commit_sha = json["commit"].as_str().unwrap();
    assert_eq!(shared.lock().unwrap().trees.get(commit_sha), Some(&t_green));
    assert!(
        std::fs::read_to_string(&md_path)
            .unwrap()
            .contains("Opened PR #100")
    );

    // Second invocation is idempotent and returns `existing`.
    let again = run_cn(&api, &["--reason", "cargo CI failed on main"]);
    assert!(again.status.success());
    let json2: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(json2["status"], "existing");
    assert_eq!(json2["pr"], 100);
    assert_eq!(shared.lock().unwrap().opened.len(), 1);
}

#[test]
fn undo_since_green_already_green_and_refusal_guards() {
    // 1. Already green -> exit 0, status = already-green
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.set_branch("main", &hex('1'));
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    let (api, _) = start_server(st);
    let out = run_cn(&api, &["--reason", "check green"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "already-green");

    // 2. Untested / pending trunk -> exit 65
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "untested");
    st.set_branch("main", &hex('1'));
    let (api, _) = start_server(st);
    let out = run_cn(&api, &["--reason", "not red yet"]);
    assert_eq!(out.status.code(), Some(65));

    // 3. Expected trunk mismatch -> exit 65
    let mut st = MockState::new();
    st.add_commit(&hex('2'), &hex('b'), None, "moved");
    st.set_branch("main", &hex('2'));
    let (api, _) = start_server(st);
    let out = run_cn(&api, &["--reason", "stale", "--trunk", &hex('1')]);
    assert_eq!(out.status.code(), Some(65));

    // 4. Same tree as last green -> exit 65 (no-op external outage guard)
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.add_commit(&hex('2'), &hex('a'), Some(&hex('1')), "empty");
    st.set_branch("main", &hex('2'));
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(
        &hex('2'),
        2,
        "cargo",
        "completed",
        Some("failure"),
        "github-actions",
    );
    let (api, _) = start_server(st);
    let out = run_cn(&api, &["--reason", "infra outage"]);
    assert_eq!(out.status.code(), Some(65));

    // 5. Loop protection: trailer or merged conary/undo-green/* PR -> exit 65
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.add_commit(
        &hex('2'),
        &hex('b'),
        Some(&hex('1')),
        &format!(
            "undo: revert\n\nConary-Undo-Green: {} -> {}",
            hex('9'),
            hex('1')
        ),
    );
    st.set_branch("main", &hex('2'));
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(
        &hex('2'),
        2,
        "cargo",
        "completed",
        Some("failure"),
        "github-actions",
    );
    let (api, _) = start_server(st);
    let out = run_cn(&api, &["--reason", "recursive red"]);
    assert_eq!(out.status.code(), Some(65));

    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.add_commit(&hex('2'), &hex('b'), Some(&hex('1')), "squashed revert");
    st.set_branch("main", &hex('2'));
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(
        &hex('2'),
        2,
        "cargo",
        "completed",
        Some("failure"),
        "github-actions",
    );
    st.add_pr(
        88,
        "conary/undo-green/aaaaaaaaaaaa-111111111111",
        "main",
        "closed",
        true,
    );
    st.commit_pulls.insert(hex('2'), vec![88]);
    let (api, _) = start_server(st);
    let out = run_cn(&api, &["--reason", "recursive red pr"]);
    assert_eq!(out.status.code(), Some(65));
}

#[test]
fn undo_since_green_conflict_handoff_closed_attempt_and_check_filtering() {
    // 1. Concurrent trunk advance + merge conflict -> opens PR with conflicts=true
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.add_commit(&hex('2'), &hex('b'), Some(&hex('1')), "bad");
    st.add_commit(&hex('3'), &hex('c'), Some(&hex('2')), "later");
    st.set_branch("main", &hex('2'));
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(
        &hex('2'),
        2,
        "cargo",
        "completed",
        Some("failure"),
        "github-actions",
    );
    st.move_trunk_on_create = Some(hex('3'));
    st.merge_status = Some(409);
    let (api, shared) = start_server(st);
    let out = run_cn(&api, &["--reason", "red with conflict"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "opened");
    assert_eq!(v["conflicts"], true);
    assert!(
        shared.lock().unwrap().opened[0]
            .2
            .contains("Conflict handoff required")
    );

    // 2. Previously closed rollback PR -> already-attempted, never opens duplicate
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.add_commit(&hex('2'), &hex('b'), Some(&hex('1')), "bad");
    st.set_branch("main", &hex('2'));
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(
        &hex('2'),
        2,
        "cargo",
        "completed",
        Some("failure"),
        "github-actions",
    );
    let branch = format!("conary/undo-green/{}-{}", &hex('2')[..12], &hex('1')[..12]);
    st.add_pr(77, &branch, "main", "closed", false);
    st.pulls_from.insert(branch, vec![77]);
    let (api, shared) = start_server(st);
    let out = run_cn(&api, &["--reason", "red again"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "already-attempted");
    assert_eq!(v["pr"], 77);
    assert_eq!(v["merged"], false);
    assert!(shared.lock().unwrap().opened.is_empty());

    // 3. --ignore-check only excludes github-actions runs + --check skips skipped commits
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.add_commit(&hex('2'), &hex('b'), Some(&hex('1')), "docs skip");
    st.add_commit(&hex('3'), &hex('c'), Some(&hex('2')), "third party red");
    st.set_branch("main", &hex('3'));
    st.add_status(&hex('1'), "cargo", "success");
    st.add_check(
        &hex('2'),
        2,
        "cargo",
        "completed",
        Some("skipped"),
        "github-actions",
    );
    st.add_check(
        &hex('3'),
        3,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(
        &hex('3'),
        4,
        "auto-undo",
        "completed",
        Some("failure"),
        "third-party-app",
    );
    let (api, _) = start_server(st);
    let out = run_cn(
        &api,
        &[
            "--reason",
            "third party failed",
            "--check",
            "cargo",
            "--ignore-check",
            "auto-undo",
            "--dry-run",
        ],
    );
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "dry-run");
    assert_eq!(v["green"], hex('1'));
    assert_eq!(v["commits"].as_array().unwrap().len(), 2);
}

#[test]
fn undo_since_green_round1_hardening_recovery_utf8_merges_and_status_codes() {
    // 1. P1: Existing 2-parent merge head on rollback branch must be refused (exit 65).
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.add_commit(&hex('2'), &hex('b'), Some(&hex('1')), "bad");
    st.add_commit(&hex('4'), &hex('a'), Some(&hex('2')), "prior rollback");
    st.add_commit_parents(
        &hex('5'),
        &hex('d'),
        vec![hex('4'), hex('9')],
        "tampered merge head",
    );
    st.set_branch("main", &hex('2'));
    let branch = format!("conary/undo-green/{}-{}", &hex('2')[..12], &hex('1')[..12]);
    st.set_branch(&branch, &hex('5'));
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(
        &hex('2'),
        2,
        "cargo",
        "completed",
        Some("failure"),
        "github-actions",
    );
    let (api, shared) = start_server(st);
    let out = run_cn(&api, &["--reason", "red"]);
    assert_eq!(out.status.code(), Some(65));
    assert!(shared.lock().unwrap().opened.is_empty());

    // Valid single-parent branch with exact (trunk, green_tree) recovers cleanly.
    shared.lock().unwrap().set_branch(&branch, &hex('4'));
    let out = run_cn(&api, &["--reason", "recover"]);
    assert!(out.status.success());
    assert_eq!(shared.lock().unwrap().opened.len(), 1);

    // 2. P2-1: UTF-8 boundary on byte 18 in commit message must not panic.
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.add_commit(
        &hex('2'),
        &hex('b'),
        Some(&hex('1')),
        "12345678901234567🔥 emoji",
    );
    st.set_branch("main", &hex('2'));
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(
        &hex('2'),
        2,
        "cargo",
        "completed",
        Some("failure"),
        "github-actions",
    );
    let (api, _) = start_server(st);
    let out = run_cn(&api, &["--reason", "utf8", "--dry-run"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. P2-2: Completed check with null conclusion is Pending (exit 65), not Red.
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.add_commit(&hex('2'), &hex('b'), Some(&hex('1')), "null conclusion");
    st.set_branch("main", &hex('2'));
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(&hex('2'), 2, "cargo", "completed", None, "github-actions");
    let (api, _) = start_server(st);
    let out = run_cn(&api, &["--reason", "null conclusion"]);
    assert_eq!(out.status.code(), Some(65));

    // 4. P2-3: Default branch disappearing AFTER branch creation exits 1 (not 65).
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.add_commit(&hex('2'), &hex('b'), Some(&hex('1')), "bad");
    st.set_branch("main", &hex('2'));
    st.delete_trunk_on_create = true;
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(
        &hex('2'),
        2,
        "cargo",
        "completed",
        Some("failure"),
        "github-actions",
    );
    let (api, _) = start_server(st);
    let out = run_cn(&api, &["--reason", "vanished branch"]);
    assert_eq!(out.status.code(), Some(1));

    // 5. P2-4: Successful concurrent merge reports resulting_tree separately,
    //    and refuses (exit 1) if merged tree equals live trunk tree.
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.add_commit(&hex('2'), &hex('b'), Some(&hex('1')), "bad");
    st.add_commit(&hex('3'), &hex('c'), Some(&hex('2')), "concurrent");
    st.set_branch("main", &hex('2'));
    st.move_trunk_on_create = Some(hex('3'));
    st.merge_status = Some(201);
    st.merge_tree = Some(hex('f'));
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(
        &hex('2'),
        2,
        "cargo",
        "completed",
        Some("failure"),
        "github-actions",
    );
    let (api, _) = start_server(st);
    let out = run_cn(&api, &["--reason", "concurrent merge"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["green_tree"], hex('a'));
    assert_eq!(v["resulting_tree"], hex('f'));

    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.add_commit(&hex('2'), &hex('b'), Some(&hex('1')), "bad");
    st.add_commit(
        &hex('3'),
        &hex('c'),
        Some(&hex('2')),
        "concurrent already reverted",
    );
    st.set_branch("main", &hex('2'));
    st.move_trunk_on_create = Some(hex('3'));
    st.merge_status = Some(201);
    st.merge_tree = Some(hex('c'));
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(
        &hex('2'),
        2,
        "cargo",
        "completed",
        Some("failure"),
        "github-actions",
    );
    let (api, _) = start_server(st);
    let out = run_cn(&api, &["--reason", "no-op concurrent merge"]);
    assert_eq!(out.status.code(), Some(1));

    // Concurrent trunk moved back to green (HTTP 204 Merged::Already) must also
    // refuse with exit 1 and open no PR because trees are identical.
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "good");
    st.add_commit(&hex('2'), &hex('b'), Some(&hex('1')), "bad");
    st.set_branch("main", &hex('2'));
    st.move_trunk_on_create = Some(hex('1'));
    st.merge_status = Some(204);
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(
        &hex('2'),
        2,
        "cargo",
        "completed",
        Some("failure"),
        "github-actions",
    );
    let (api, shared) = start_server(st);
    let out = run_cn(&api, &["--reason", "already merged no-op"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(shared.lock().unwrap().opened.is_empty());

    // 6. P2-5: Blank --check, --ignore-check, and --ignore-status are refused
    //    upfront (exit 65) BEFORE any GitHub request (503 server would exit 75).
    let mut st = MockState::new();
    st.fail_with_503 = true;
    let (api, _) = start_server(st);
    for (flag, val) in [
        ("--check", "  "),
        ("--ignore-check", ""),
        ("--ignore-status", " "),
    ] {
        let out = run_cn(&api, &["--reason", "blank flag", flag, val]);
        assert_eq!(
            out.status.code(),
            Some(65),
            "expected upfront exit 65 for {flag} {val:?}, got {:?}",
            out.status.code()
        );
    }

    // 7. Multi-parent merge walks first-parent only + HTTP 503 maps to exit 75.
    let mut st = MockState::new();
    st.add_commit(&hex('1'), &hex('a'), None, "first-parent green");
    st.add_commit(&hex('8'), &hex('8'), None, "side branch");
    st.add_commit_parents(&hex('2'), &hex('b'), vec![hex('1'), hex('8')], "merge PR");
    st.set_branch("main", &hex('2'));
    st.add_check(
        &hex('1'),
        1,
        "cargo",
        "completed",
        Some("success"),
        "github-actions",
    );
    st.add_check(
        &hex('8'),
        2,
        "cargo",
        "completed",
        Some("failure"),
        "github-actions",
    );
    st.add_status(&hex('2'), "ci", "failure");
    st.add_status(&hex('2'), "ci", "success");
    let (api, _) = start_server(st);
    let out = run_cn(&api, &["--reason", "merge history", "--dry-run"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["green"], hex('1'));

    let mut st = MockState::new();
    st.fail_with_503 = true;
    let (api, _) = start_server(st);
    let out = run_cn(&api, &["--reason", "outage"]);
    assert_eq!(out.status.code(), Some(75));
}
