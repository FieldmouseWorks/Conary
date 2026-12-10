//! The REST client against a stand-in GitHub on a local port: what it asks,
//! and how it reads each answer.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;

use super::*;
use crate::cache::Scope;

/// Serves `answers` in turn, one per connection, and sends back each
/// request's head (its request line and headers, lower-cased), then a blank
/// line and its body as it came. The body is read, and the request sent
/// back, before the answer goes out, so every request a client has an answer
/// to is already on the channel when its call returns. An answer the client
/// stops reading, past its size limit, is let go.
fn github(answers: Vec<&'static str>) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for answer in answers {
            let (mut conn, _) = listener.accept().unwrap();
            let mut head = String::new();
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                head.push_str(&line.to_lowercase());
            }
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .map_or(0, |n| n.trim().parse().unwrap());
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            _ = tx.send(format!("{head}\r\n{}", String::from_utf8(body).unwrap()));
            _ = conn.write_all(answer.as_bytes());
        }
    });
    (base, rx)
}

const PULL: &str = r#"{"number":7,"state":"open","title":"t","body":null,"user":{"login":"a","id":1,"type":"User"},"merged":false,"merged_at":null,"merge_commit_sha":null,"base":{"sha":"b","ref":"main","repo":null},"head":{"sha":"h","ref":"x","repo":null}}"#;

fn ok(etag: &str) -> &'static str {
    format!(
        "HTTP/1.1 200 OK\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PULL}",
        PULL.len()
    )
    .leak()
}

const NOT_MODIFIED: &str = "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n";

#[test]
fn asks_whether_what_it_kept_is_current_and_reads_it_on_a_304() {
    let dir = tempfile::tempdir().unwrap();
    let (base, heads) = github(vec![ok("\"v1\""), NOT_MODIFIED]);
    let api = Api::new(&base, Tokens::given("t"))
        .with_etags(Cache::open(dir.path()).unwrap().etags(Scope::Ledger));
    assert_eq!(api.pull("o/r", 7).unwrap().head.sha, "h");
    assert!(!heads.recv().unwrap().contains("if-none-match"));
    // The second answer has no body: what it reads is what was kept.
    assert_eq!(api.pull("o/r", 7).unwrap().head.sha, "h");
    assert!(heads.recv().unwrap().contains("if-none-match: \"v1\"\r\n"));
}

/// A kept body that doesn't parse is a miss, though GitHub says it's
/// current: the read is asked again with no ETag, and what GitHub answers
/// then is the answer, and kept.
#[test]
fn a_kept_body_that_doesnt_parse_is_asked_for_again_plainly() {
    let dir = tempfile::tempdir().unwrap();
    let etags = Cache::open(dir.path()).unwrap().etags(Scope::Ledger);
    let url = |base: &str| format!("{base}/repos/o/r/pulls/7");
    let (base, heads) = github(vec![NOT_MODIFIED, ok("\"v2\""), NOT_MODIFIED]);
    etags.put(&url(&base), "\"v1\"", b"{not json").unwrap();
    let api = Api::new(&base, Tokens::given("t")).with_etags(etags.clone());
    assert_eq!(api.pull("o/r", 7).unwrap().head.sha, "h");
    assert!(heads.recv().unwrap().contains("if-none-match: \"v1\"\r\n"));
    assert!(!heads.recv().unwrap().contains("if-none-match"));
    assert_eq!(etags.get(&url(&base)).unwrap().0, "\"v2\"");
    // What was asked again is what's kept now, and read on a 304.
    assert_eq!(api.pull("o/r", 7).unwrap().head.sha, "h");
    assert!(heads.recv().unwrap().contains("if-none-match: \"v2\"\r\n"));
}

#[test]
fn without_etags_it_asks_plainly() {
    let (base, heads) = github(vec![ok("\"v1\""), ok("\"v1\"")]);
    let api = Api::new(&base, Tokens::given("t"));
    api.pull("o/r", 7).unwrap();
    api.pull("o/r", 7).unwrap();
    assert!(!heads.recv().unwrap().contains("if-none-match"));
    assert!(!heads.recv().unwrap().contains("if-none-match"));
}

fn error(status: &str, headers: &str) -> ApiError {
    error_with(status, headers, "{}")
}

fn error_with(status: &str, headers: &str, body: &str) -> ApiError {
    let answer = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let (base, _heads) = github(vec![answer.leak()]);
    Api::new(&base, Tokens::given("t"))
        .pull("o/r", 7)
        .unwrap_err()
}

#[test]
fn tells_github_unavailable_from_a_request_refused() {
    // The primary rate limit spent, a secondary one, too many requests,
    // GitHub's own trouble: ask again later.
    assert!(error("403 Forbidden", "X-RateLimit-Remaining: 0\r\n").unavailable);
    assert!(error("403 Forbidden", "Retry-After: 60\r\n").unavailable);
    assert!(error("429 Too Many Requests", "").unavailable);
    assert!(error("502 Bad Gateway", "").unavailable);
    // A secondary limit with neither header: its message says so.
    let secondary = r#"{"message":"You have exceeded a secondary rate limit. Please wait a few minutes before you try again."}"#;
    assert!(
        error_with(
            "403 Forbidden",
            "X-RateLimit-Remaining: 4990\r\n",
            secondary
        )
        .unavailable
    );
    // Not allowed, or not a request GitHub takes: asking again won't help.
    let refused = r#"{"message":"Resource not accessible by personal access token"}"#;
    assert!(!error_with("403 Forbidden", "X-RateLimit-Remaining: 4990\r\n", refused).unavailable);
    assert!(!error("403 Forbidden", "X-RateLimit-Remaining: 4999\r\n").unavailable);
    assert!(!error("401 Unauthorized", "").unavailable);
    assert!(!error("422 Unprocessable Entity", "").unavailable);
}

#[test]
fn degraded_reads_keep_the_api_errors_cause_without_response_bodies() {
    use crate::flow::Read as _;
    use crate::flow::degraded::why;

    let body = r#"{"message":"secret-body-text-must-not-leak"}"#;
    let secondary =
        r#"{"message":"You have exceeded a secondary rate limit. secret-body-text-must-not-leak"}"#;

    let cases: Vec<(&str, ApiError, &str)> = vec![
        ("502", error_with("502 Bad Gateway", "", body), "HTTP 502"),
        (
            "503",
            error_with("503 Service Unavailable", "", body),
            "HTTP 503",
        ),
        (
            "429",
            error_with("429 Too Many Requests", "", body),
            "HTTP 429",
        ),
        (
            "403 primary",
            error_with("403 Forbidden", "X-RateLimit-Remaining: 0\r\n", body),
            "HTTP 403 primary rate limit",
        ),
        (
            "403 secondary header",
            error_with("403 Forbidden", "Retry-After: 60\r\n", body),
            "HTTP 403 secondary rate limit",
        ),
        (
            "403 secondary body",
            error_with(
                "403 Forbidden",
                "X-RateLimit-Remaining: 4990\r\n",
                secondary,
            ),
            "HTTP 403 secondary rate limit",
        ),
        // The primary limit's message, without its header: primary, not
        // secondary (Conary#678).
        (
            "403 primary body",
            error_with(
                "403 Forbidden",
                "X-RateLimit-Remaining: 4990\r\n",
                r#"{"message":"API rate limit exceeded for installation ID 1."}"#,
            ),
            "HTTP 403 primary rate limit",
        ),
        (
            "404 refusal",
            error_with("404 Not Found", "", body),
            "HTTP 404",
        ),
        (
            "403 refusal",
            error_with("403 Forbidden", "X-RateLimit-Remaining: 4999\r\n", body),
            "HTTP 403",
        ),
    ];
    for (name, err, want) in cases {
        let reason = why(&err);
        assert!(
            reason.contains(want),
            "{name}: got {reason:?}, want {want:?}"
        );
        assert!(
            !reason.contains("secret-body-text-must-not-leak"),
            "{name}: leaked body in {reason:?}"
        );
    }

    // GraphQL RATE_LIMITED.
    let gql = whole(
        "200 OK",
        r#"{"errors":[{"type":"RATE_LIMITED","message":"secret-body-text-must-not-leak"}]}"#,
    );
    let (base, _) = github(vec![gql.leak()]);
    let err = Api::new(&base, Tokens::given("t"))
        .snapshot("o/r", 7)
        .unwrap_err();
    let reason = why(&err);
    assert!(reason.contains("GraphQL RATE_LIMITED"), "{reason:?}");
    assert!(
        !reason.contains("secret-body-text-must-not-leak"),
        "{reason:?}"
    );

    // Call timeout.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut head = [0; 1024];
        _ = conn.read(&mut head);
        thread::sleep(std::time::Duration::from_secs(5));
    });
    let err = Api::through(
        &base,
        Tokens::given("t"),
        None,
        std::time::Duration::from_millis(100),
    )
    .pull("o/r", 7)
    .unwrap_err();
    let reason = why(&err);
    assert!(reason.contains("timeout"), "{reason:?}");

    // Connection failure (closed port).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let err = Api::new(&base, Tokens::given("t"))
        .pull("o/r", 7)
        .unwrap_err();
    let reason = why(&err);
    assert!(
        reason.contains("connection") || reason.contains("I/O"),
        "{reason:?}"
    );

    // Token command exit 75.
    let dir = tempfile::tempdir().unwrap();
    let script = crate::tokens::tests::script(dir.path(), "exit 75");
    let err = Api::new("http://127.0.0.1:1", Tokens::command(&script).unwrap())
        .pull("o/r", 7)
        .unwrap_err();
    let reason = why(&err);
    assert!(reason.contains("token command exited 75"), "{reason:?}");
}

#[test]
fn a_refusal_keeps_what_github_said_of_it() {
    // A write GitHub won't take says which of its causes it was.
    let invalid = r#"{"message":"Invalid tree info","errors":[{"resource":"Tree","field":"base_tree","code":"invalid"}],"documentation_url":"https://docs.github.com"}"#;
    let (base, _heads) = github(vec![whole("422 Unprocessable Entity", invalid).leak()]);
    let err = Api::new(&base, Tokens::given("t"))
        .send::<serde_json::Value>(false, "/repos/o/r/git/trees", &serde_json::json!({}))
        .unwrap_err();
    assert!(!err.unavailable);
    assert_eq!(
        err.to_string(),
        format!(
            "GitHub: {base}/repos/o/r/git/trees: http status: 422: Invalid tree info \
             [{{\"code\":\"invalid\",\"field\":\"base_tree\",\"resource\":\"Tree\"}}]"
        )
    );
    // Any refused status, a read's too, and GitHub's own trouble.
    let said = r#"{"message":"Bad credentials"}"#;
    assert!(
        error_with("401 Unauthorized", "", said)
            .to_string()
            .ends_with("http status: 401: Bad credentials")
    );
    let said = r#"{"message":"Server Error"}"#;
    let err = error_with("502 Bad Gateway", "", said);
    assert!(err.unavailable);
    assert!(err.to_string().ends_with("http status: 502: Server Error"));
    // An answer that isn't GitHub's says nothing more than its status.
    assert!(
        error_with("422 Unprocessable Entity", "", "<html>")
            .to_string()
            .ends_with("http status: 422")
    );
    // A long or many-lined message comes on one line, cut short.
    let long = format!(r#"{{"message":"one\ntwo  {}"}}"#, "x".repeat(1000));
    let said = error_with("422 Unprocessable Entity", "", &long).to_string();
    let said = said.split("http status: 422: ").nth(1).unwrap();
    assert!(said.starts_with("one two xxx"), "{said}");
    assert!(said.ends_with('…'), "{said}");
    assert_eq!(said.chars().count(), MAX_SAID + 1);
}

#[test]
fn a_rerun_and_a_rerequest_are_asked_as_github_takes_them_and_a_refusal_keeps_its_words() {
    use crate::{flow::Write as _, train::Forge as _};
    let refused = r#"{"message":"Unable to re-run this workflow run because it was created over a month ago"}"#;
    let (base, heads) = github(vec![
        whole("201 Created", "").leak(),
        whole("403 Forbidden", refused).leak(),
        whole("201 Created", "").leak(),
        whole("201 Created", "{}").leak(),
    ]);
    let api = Api::new(&base, Tokens::given("t"));
    api.rerun("o/r", 42).unwrap();
    assert!(
        heads
            .recv()
            .unwrap()
            .starts_with("post /repos/o/r/actions/runs/42/rerun http/1.1")
    );
    let err = api.rerun("o/r", 43).unwrap_err();
    assert!(!err.unavailable);
    // GitHub's words, as it gave them, beside the error's own account.
    assert_eq!(
        err.said(),
        Some("Unable to re-run this workflow run because it was created over a month ago")
    );
    assert!(err.to_string().contains("http status: 403"), "{err}");
    heads.recv().unwrap();
    api.rerun_failed_jobs("o/r", 42).unwrap();
    assert!(
        heads
            .recv()
            .unwrap()
            .starts_with("post /repos/o/r/actions/runs/42/rerun-failed-jobs http/1.1")
    );
    api.rerequest("o/r", 9).unwrap();
    assert!(
        heads
            .recv()
            .unwrap()
            .starts_with("post /repos/o/r/check-suites/9/rerequest http/1.1")
    );
    // An error GitHub said nothing of has no words to quote.
    assert_eq!(error("404 Not Found", "").said(), None);
}

#[test]
fn no_answer_at_all_is_github_unavailable() {
    // A port nothing listens on.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    assert!(
        Api::new(&base, Tokens::given("t"))
            .pull("o/r", 7)
            .unwrap_err()
            .unavailable
    );
}

#[test]
fn an_answer_that_stalls_is_cut_off_as_github_unavailable() {
    // Each connection is held open, and answered with `start` at most.
    for start in [
        "",
        "HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n{\"number\"",
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut head = [0; 1024];
            _ = conn.read(&mut head);
            conn.write_all(start.as_bytes()).unwrap();
            thread::sleep(std::time::Duration::from_secs(30));
        });
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let api = Api::through(
                &base,
                Tokens::given("t"),
                None,
                std::time::Duration::from_millis(300),
            );
            _ = tx.send(api.pull("o/r", 7));
        });
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a stalled call is cut off");
        assert!(got.unwrap_err().unavailable, "{start:?}");
    }
}

#[test]
fn a_request_that_can_never_be_made_is_not_github_unavailable() {
    // A root that isn't a URL, and a token no header can carry: asking again
    // fails the same way.
    let err = Api::new("not a url", Tokens::given("t"))
        .pull("o/r", 7)
        .unwrap_err();
    assert!(!err.unavailable, "{err}");
    let (base, _heads) = github(vec![]);
    let err = Api::new(&base, Tokens::given("t\nx"))
        .pull("o/r", 7)
        .unwrap_err();
    assert!(!err.unavailable, "{err}");
}

/// What a read and a write each make of `answer`.
fn both(answer: String) -> [ApiError; 2] {
    let answer: &'static str = answer.leak();
    let (base, _heads) = github(vec![answer, answer]);
    let api = Api::new(&base, Tokens::given("t"));
    let read = api.pull("o/r", 7).unwrap_err();
    let write = api
        .send::<serde_json::Value>(false, "/repos/o/r/git/trees", &serde_json::json!({}))
        .unwrap_err();
    [read, write]
}

/// An answer whose body ends, connection closed, before its length says.
fn cut_off(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len() + 100
    )
}

fn whole(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn a_jobs_attempt_and_its_runs_are_read_as_github_says_them() {
    use crate::{attest::Actions as _, train::Forge as _};
    let (base, heads) = github(vec![
        whole(
            "200 OK",
            r#"{"id":7,"run_id":42,"run_attempt":1,"runner_name":"fresh-1"}"#,
        )
        .leak(),
        whole(
            "200 OK",
            r#"{"id":42,"run_attempt":2,"status":"in_progress"}"#,
        )
        .leak(),
    ]);
    let api = Api::new(&base, Tokens::given("t"));
    let job = api.job("o/r", 7).unwrap().unwrap();
    assert_eq!((job.run_id, job.run_attempt), (42, 1));
    heads.recv().unwrap();
    let run = api.workflow_run("o/r", 42).unwrap();
    assert_eq!((run.run_attempt, run.status.as_str()), (2, "in_progress"));
    let asked = heads.recv().unwrap();
    assert!(asked.starts_with("get /repos/o/r/actions/runs/42 http/1.1"));
}

#[test]
fn an_answer_cut_off_is_github_unavailable() {
    // An answer, or a 403's message that would tell a secondary limit from a
    // refusal, lost partway: the network's doing, so ask again.
    for answer in [
        cut_off("200 OK", "", "{\"number\":"),
        cut_off("403 Forbidden", "", "{\"message\":\"You have exc"),
        cut_off("403 Forbidden", "X-RateLimit-Remaining: 4990\r\n", ""),
    ] {
        for err in both(answer.clone()) {
            assert!(err.unavailable, "{answer:?}: {err}");
        }
    }
}

#[test]
fn an_answer_too_big_or_not_json_stays_failed() {
    // A refusal whose message is past what's read of it, an answer past the
    // client's size limit, or one that isn't what was asked for: the same
    // next time.
    let long_refusal = format!(r#"{{"message":"{}"}}"#, "x".repeat(MAX_MESSAGE as usize));
    let huge = format!(r#"{{"x":"{}"}}"#, "x".repeat(11 * 1024 * 1024));
    for answer in [
        whole("403 Forbidden", &long_refusal),
        whole("200 OK", &huge),
        whole("200 OK", "not json"),
    ] {
        for err in both(answer) {
            assert!(!err.unavailable, "{err}");
        }
    }
}

/// What a read and a write each make of a proxy that answers a tunnel with
/// `answer`.
fn through_proxy(answer: &'static str) -> [ApiError; 2] {
    let (proxy, heads) = github(vec![answer, answer]);
    let api = Api::through(
        "https://127.0.0.1:1",
        Tokens::given("t"),
        Some(ureq::Proxy::new(&proxy).unwrap()),
        CALL_FOR,
    );
    let read = api.pull("o/r", 7).unwrap_err();
    assert!(heads.recv().unwrap().starts_with("connect "));
    let write = api
        .send::<serde_json::Value>(false, "/repos/o/r/git/trees", &serde_json::json!({}))
        .unwrap_err();
    assert!(heads.recv().unwrap().starts_with("connect "));
    [read, write]
}

#[test]
fn a_proxy_that_refuses_is_not_github_unavailable() {
    // Credentials missing or wrong, or the proxy's policy: asking again gets
    // the same refusal.
    for answer in [
        "HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
    ] {
        for err in through_proxy(answer) {
            assert!(!err.unavailable, "{answer:?}: {err}");
        }
    }
}

#[test]
fn a_proxy_in_trouble_or_gone_is_github_unavailable() {
    // The proxy can't reach GitHub, is overloaded, or drops the connection
    // without an answer.
    for answer in [
        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
        "",
    ] {
        for err in through_proxy(answer) {
            assert!(err.unavailable, "{answer:?}: {err}");
        }
    }
}

#[test]
fn each_request_is_asked_with_its_repository_s_token() {
    let dir = tempfile::tempdir().unwrap();
    let script = crate::tokens::tests::script(dir.path(), "echo \"for-$1\" | tr / -");
    let (base, heads) = github(vec![ok("\"v1\""), ok("\"v1\"")]);
    let api = Api::new(&base, Tokens::command(&script).unwrap());
    api.pull("a/r", 7).unwrap();
    assert!(
        heads
            .recv()
            .unwrap()
            .contains("authorization: bearer for-a-r\r\n")
    );
    api.pull("b/s", 7).unwrap();
    assert!(
        heads
            .recv()
            .unwrap()
            .contains("authorization: bearer for-b-s\r\n")
    );
}

#[test]
fn reads_a_path_s_repository() {
    for (path, repo) in [
        ("/repos/o/r/pulls/7", Some("o/r")),
        ("/repos/o/r", Some("o/r")),
        ("/repos/o/r?x=1", Some("o/r")),
        ("/repos/o/r/git/refs/notes/conary", Some("o/r")),
        ("/repos/o", None),
        ("/repos//r/pulls", None),
        ("/repos/o//pulls", None),
        ("/user", None),
    ] {
        assert_eq!(repo_of(path), repo, "{path}");
    }
}

#[test]
fn the_trains_merges_say_merged_already_there_or_conflict() {
    use crate::branches::{Branches, Merged};
    let made = r#"{"sha":"m","commit":{"tree":{"sha":"t"}}}"#;
    let answers: Vec<&'static str> = vec![
        whole("201 Created", made).leak(),
        whole("204 No Content", "").leak(),
        whole("409 Conflict", r#"{"message":"Merge conflict"}"#).leak(),
        whole("404 Not Found", r#"{"message":"Head does not exist"}"#).leak(),
    ];
    let (base, heads) = github(answers);
    let api = Api::new(&base, Tokens::given("t"));
    let merge = || api.merge("o/r", "conary/build/x", "h", "Merge #1");
    assert_eq!(
        merge().unwrap(),
        Merged::Commit {
            sha: "m".into(),
            tree: "t".into()
        }
    );
    assert!(heads.recv().unwrap().starts_with("post /repos/o/r/merges "));
    assert_eq!(merge().unwrap(), Merged::Already);
    assert_eq!(merge().unwrap(), Merged::Conflict);
    assert!(merge().is_err());
}

#[test]
fn the_trains_branches_are_read_made_and_deleted_by_name() {
    use crate::branches::Branches;
    let refs = r#"[{"ref":"refs/heads/conary/train/a","object":{"sha":"s"}}]"#;
    let answers: Vec<&'static str> = vec![
        whole("200 OK", r#"{"object":{"sha":"s"}}"#).leak(),
        whole("404 Not Found", "{}").leak(),
        whole("200 OK", refs).leak(),
        whole("201 Created", "{}").leak(),
        whole("204 No Content", "").leak(),
        whole(
            "422 Unprocessable Entity",
            r#"{"message":"Reference does not exist"}"#,
        )
        .leak(),
        whole(
            "403 Forbidden",
            r#"{"message":"Resource not accessible by integration"}"#,
        )
        .leak(),
    ];
    let (base, heads) = github(answers);
    let api = Api::new(&base, Tokens::given("t"));
    assert_eq!(api.branch("o/r", "main").unwrap(), Some("s".into()));
    assert!(
        heads
            .recv()
            .unwrap()
            .starts_with("get /repos/o/r/git/ref/heads/main ")
    );
    assert_eq!(api.branch("o/r", "gone").unwrap(), None);
    heads.recv().unwrap();
    assert_eq!(api.branches("o/r", "conary/").unwrap(), ["conary/train/a"]);
    assert!(
        heads
            .recv()
            .unwrap()
            .starts_with("get /repos/o/r/git/matching-refs/heads/conary/ ")
    );
    api.create_branch("o/r", "conary/train/a", "s").unwrap();
    assert!(
        heads
            .recv()
            .unwrap()
            .starts_with("post /repos/o/r/git/refs ")
    );
    api.delete_branch("o/r", "conary/train/a").unwrap();
    assert!(
        heads
            .recv()
            .unwrap()
            .starts_with("delete /repos/o/r/git/refs/heads/conary/train/a ")
    );
    // Already gone is gone; refused isn't.
    api.delete_branch("o/r", "conary/train/a").unwrap();
    assert!(api.delete_branch("o/r", "conary/train/a").is_err());
}

#[test]
fn a_prs_merge_is_at_its_head_the_way_the_repo_merges_or_refused() {
    use crate::train::{Forge, Message, PrMerge};
    let squash_only =
        r#"{"allow_squash_merge":true,"allow_merge_commit":false,"allow_rebase_merge":false}"#;
    let rebase_only =
        r#"{"allow_squash_merge":false,"allow_merge_commit":false,"allow_rebase_merge":true}"#;
    let answers: Vec<&'static str> = vec![
        whole("200 OK", squash_only).leak(),
        whole("200 OK", r#"{"merged":true}"#).leak(),
        whole("200 OK", "{}").leak(),
        whole(
            "405 Method Not Allowed",
            r#"{"message":"Required status check \"conary/train\" is expected."}"#,
        )
        .leak(),
        whole("200 OK", rebase_only).leak(),
        whole("200 OK", r#"{"merged":true}"#).leak(),
        whole("200 OK", squash_only).leak(),
        whole("502 Bad Gateway", "{}").leak(),
    ];
    let (base, heads) = github(answers);
    let api = Api::new(&base, Tokens::given("t"));
    let message = Message::new("area: a change", 7, ["area: x\n\nCo-authored-by: A <a@b>"]);
    let sent = |heads: &std::sync::mpsc::Receiver<String>, repo: &str| {
        let merge = heads.recv().unwrap();
        assert!(
            merge.starts_with(&format!("put /repos/{repo}/pulls/7/merge ")),
            "{merge}"
        );
        serde_json::from_str::<serde_json::Value>(merge.split("\r\n\r\n").last().unwrap()).unwrap()
    };
    assert_eq!(
        api.land("o/squash", 7, "h", &message).unwrap(),
        PrMerge::Merged
    );
    assert!(heads.recv().unwrap().starts_with("get /repos/o/squash "));
    assert_eq!(
        sent(&heads, "o/squash"),
        serde_json::json!({"sha": "h", "merge_method": "squash",
            "commit_title": "area: a change (#7)", "commit_message": "Co-authored-by: A <a@b>"})
    );
    // A repo whose methods GitHub didn't say gets GitHub's default, a
    // merge commit, which says the message too.
    assert_eq!(
        api.land("o/default", 7, "h", &message).unwrap(),
        PrMerge::Refused("Required status check \"conary/train\" is expected.".into())
    );
    assert!(heads.recv().unwrap().starts_with("get /repos/o/default "));
    assert_eq!(
        sent(&heads, "o/default"),
        serde_json::json!({"sha": "h",
            "commit_title": "area: a change (#7)", "commit_message": "Co-authored-by: A <a@b>"})
    );
    // A rebase makes no commit of its own to say it.
    assert_eq!(
        api.land("o/rebase", 7, "h", &message).unwrap(),
        PrMerge::Merged
    );
    assert!(heads.recv().unwrap().starts_with("get /repos/o/rebase "));
    assert_eq!(
        sent(&heads, "o/rebase"),
        serde_json::json!({"sha": "h", "merge_method": "rebase"})
    );
    assert!(
        api.land("o/fail", 7, "h", &message)
            .unwrap_err()
            .unavailable
    );
}

#[test]
fn the_trains_status_is_its_own_context() {
    use crate::train::{Forge, Mark};
    let answers: Vec<&'static str> = vec![
        whole("201 Created", "{}").leak(),
        whole("201 Created", "{}").leak(),
        whole("201 Created", "{}").leak(),
    ];
    let (base, heads) = github(answers);
    let api = Api::new(&base, Tokens::given("t"));
    let long = "x".repeat(200);
    api.mark("o/r", "h", Mark::Landing, &long, None).unwrap();
    let posted = heads.recv().unwrap();
    assert!(
        posted.starts_with("post /repos/o/r/statuses/h "),
        "{posted}"
    );
    let body: serde_json::Value =
        serde_json::from_str(posted.split("\r\n\r\n").last().unwrap()).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"state": "success", "context": "conary/train", "description": "x".repeat(140)})
    );
    api.mark("o/r", "h", Mark::Red, "red", Some("https://ci/1"))
        .unwrap();
    let posted = heads.recv().unwrap();
    let body: serde_json::Value =
        serde_json::from_str(posted.split("\r\n\r\n").last().unwrap()).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"state": "failure", "context": "conary/train", "description": "red", "target_url": "https://ci/1"})
    );
    api.mark("o/r", "h", Mark::Refused, "no", None).unwrap();
    let posted = heads.recv().unwrap();
    let body: serde_json::Value =
        serde_json::from_str(posted.split("\r\n\r\n").last().unwrap()).unwrap();
    assert_eq!(body["state"], "error");
}

#[test]
fn a_422_status_cap_error_is_recognized_distinctly_from_other_422s() {
    use crate::flow::Write;
    let cap_body = r#"{"message":"Validation Failed","errors":[{"resource":"Status","code":"custom","message":"This SHA and context has reached the maximum number of statuses."}]}"#;
    let other_422 = r#"{"message":"No commit found for SHA: deadbeef"}"#;
    let answers: Vec<&'static str> = vec![
        whole("422 Unprocessable Entity", cap_body).leak(),
        whole("422 Unprocessable Entity", other_422).leak(),
        whole("403 Forbidden", cap_body).leak(),
    ];
    let (base, _heads) = github(answers);
    let api = Api::new(&base, Tokens::given("t"));

    let cap = api
        .status("o/r", "h", crate::flow::SETTLED, false, "pending")
        .unwrap_err();
    assert!(cap.status_cap(), "{cap:?}");
    assert!(!cap.unavailable);

    let other = api
        .status("o/r", "h", crate::flow::SETTLED, false, "pending")
        .unwrap_err();
    assert!(!other.status_cap(), "{other:?}");

    let forbidden = api
        .status("o/r", "h", crate::flow::SETTLED, false, "pending")
        .unwrap_err();
    assert!(!forbidden.status_cap(), "{forbidden:?}");
}

#[test]
fn an_undo_makes_its_revert_opens_its_pr_and_finds_every_one_from_its_branch() {
    use crate::undo::Reverts;
    let answers: Vec<&'static str> = vec![
        whole("201 Created", r#"{"sha":"r"}"#).leak(),
        whole("201 Created", r#"{"number":9}"#).leak(),
        whole("200 OK", r#"[{"number":7},{"number":9}]"#).leak(),
        whole("200 OK", "[]").leak(),
    ];
    let (base, heads) = github(answers);
    let api = Api::new(&base, Tokens::given("t"));
    let body = |request: String| -> serde_json::Value {
        serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap()
    };
    assert_eq!(api.make_commit("o/r", "t", "a", "undo").unwrap(), "r");
    let made = heads.recv().unwrap();
    assert!(made.starts_with("post /repos/o/r/git/commits "));
    assert_eq!(
        body(made),
        serde_json::json!({"message": "undo", "tree": "t", "parents": ["a"]})
    );
    let branch = "conary/undo/x/1";
    assert_eq!(api.open_pull("o/r", branch, "main", "ti", "bo").unwrap(), 9);
    let opened = heads.recv().unwrap();
    assert!(opened.starts_with("post /repos/o/r/pulls "));
    assert_eq!(
        body(opened),
        serde_json::json!({"title": "ti", "head": branch, "base": "main", "body": "bo"})
    );
    // Only the repo's own branch, GitHub filtering by OWNER:BRANCH, and
    // every PR from it, closed and merged too, oldest first.
    assert_eq!(api.pulls_from("o/r", branch).unwrap(), [7, 9]);
    assert!(heads.recv().unwrap().starts_with(&format!(
        "get /repos/o/r/pulls?state=all&head=o:{branch}&sort=created&direction=asc&per_page=100&page=1 "
    )));
    assert!(api.pulls_from("o/r", branch).unwrap().is_empty());
}

fn answer(body: String) -> &'static str {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .leak()
}

#[test]
fn a_comparisons_files_are_read_with_where_renames_started_and_which_paths_are_new() {
    let body = r#"{"merge_base_commit":{"sha":"b"},"files":[
        {"filename":"src/a.rs","status":"modified"},
        {"filename":"CODEOWNERS.bak","previous_filename":"CODEOWNERS","status":"renamed"},
        {"filename":"docs/new.md","status":"added"},
        {"filename":"docs/copy.md","previous_filename":"docs/a.md","status":"copied"},
        {"filename":"docs/gone.md","status":"removed"}]}"#;
    let (base, heads) = github(vec![answer(body.into())]);
    let api = Api::new(&base, Tokens::given("t"));
    let got = api.files("o/r", "b", "h").unwrap();
    assert!(
        heads
            .recv()
            .unwrap()
            .starts_with("get /repos/o/r/compare/b...h?per_page=1 ")
    );
    assert!(!got.cut);
    assert_eq!(
        got.files,
        [
            Touched {
                path: "src/a.rs".into(),
                from: None,
            },
            Touched {
                path: "CODEOWNERS.bak".into(),
                from: Some("CODEOWNERS".into()),
            },
            Touched {
                path: "docs/new.md".into(),
                from: None,
            },
            Touched {
                path: "docs/copy.md".into(),
                from: Some("docs/a.md".into()),
            },
            Touched {
                path: "docs/gone.md".into(),
                from: None,
            }
        ]
    );
}

#[test]
fn a_comparison_listing_as_many_files_as_github_lists_may_be_cut_short() {
    let files: Vec<String> = (0..COMPARED_FILES)
        .map(|i| format!(r#"{{"filename":"f{i}"}}"#))
        .collect();
    let body = format!(
        r#"{{"merge_base_commit":{{"sha":"b"}},"files":[{}]}}"#,
        files.join(",")
    );
    let (base, _heads) = github(vec![answer(body)]);
    let got = Api::new(&base, Tokens::given("t"))
        .files("o/r", "b", "h")
        .unwrap();
    assert_eq!((got.files.len(), got.cut), (COMPARED_FILES, true));
    let shorter = compared(Vec::new());
    assert!(!shorter.cut && shorter.files.is_empty());
}

#[test]
fn delete_branch_only_ignores_422_for_missing_reference() {
    use crate::branches::Branches;

    let answers: Vec<&'static str> = vec![
        whole(
            "422 Unprocessable Entity",
            r#"{"message":"Reference does not exist"}"#,
        )
        .leak(),
        whole(
            "422 Unprocessable Entity",
            r#"{"message":"Cannot delete protected branch"}"#,
        )
        .leak(),
        whole(
            "422 Unprocessable Entity",
            r#"{"message":"Validation Failed"}"#,
        )
        .leak(),
        whole("422 Unprocessable Entity", "").leak(),
    ];
    let (base, _heads) = github(answers);
    let api = Api::new(&base, Tokens::given("t"));

    // Reference does not exist -> Ok(())
    api.delete_branch("o/r", "gone").unwrap();

    // Protected branch / other validation 422 / empty 422 -> Err
    let err = api.delete_branch("o/r", "protected").unwrap_err();
    assert_eq!(err.cause(), Some(&ApiCause::HttpStatus(422)));
    assert!(
        err.to_string().contains("Cannot delete protected branch"),
        "{err}"
    );

    let err = api.delete_branch("o/r", "bad").unwrap_err();
    assert_eq!(err.cause(), Some(&ApiCause::HttpStatus(422)));
    assert!(err.to_string().contains("Validation Failed"), "{err}");

    let err = api.delete_branch("o/r", "empty").unwrap_err();
    assert_eq!(err.cause(), Some(&ApiCause::HttpStatus(422)));
}

mod flow;

#[path = "tests/events.rs"]
mod events;

mod pages;

mod limits;

mod keys;

mod kept;
