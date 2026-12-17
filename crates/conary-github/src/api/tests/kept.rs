//! Reads that cost nothing twice: a comparison's diff asked on condition
//! under its own key, and what full SHAs fix (a commit, a comparison of two
//! commits, by full SHA) read once for as long as an API lasts.

use std::time::Duration;

use super::*;
use crate::api::conditional::{Immutable, immutable};

const A: &str = "0123456789abcdef0123456789abcdef01234567";
const B: &str = "89abcdef0123456789abcdef0123456789abcdef";

fn tagged(etag: &str, body: &str) -> &'static str {
    format!(
        "HTTP/1.1 200 OK\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .leak()
}

fn commit(sha: &str) -> String {
    format!(r#"{{"sha":"{sha}","parents":[],"committer":null,"commit":null}}"#)
}

fn comparison() -> String {
    format!(r#"{{"merge_base_commit":{{"sha":"{A}"}},"files":[]}}"#)
}

/// Whether GitHub was asked anything more.
fn asked_again(heads: &mpsc::Receiver<String>) -> bool {
    heads.recv_timeout(Duration::from_millis(200)).is_ok()
}

/// A diff is asked on condition like any read, with the diff's media type
/// both times, and kept apart from the comparison's JSON: GitHub's ETag
/// for one isn't the other's.
#[test]
fn a_diff_is_asked_on_condition_under_its_own_key() {
    let dir = tempfile::tempdir().unwrap();
    let etags = Cache::open(dir.path()).unwrap().etags(Scope::Ledger);
    let patch = "diff --git a/x b/x\n+y\n";
    let (base, heads) = github(vec![tagged("\"d1\"", patch), NOT_MODIFIED]);
    let api = Api::new(&base, Tokens::given("t")).with_etags(etags.clone());
    assert_eq!(api.diff("o/r", "main", "h").unwrap(), patch);
    let first = heads.recv().unwrap();
    assert!(
        first.starts_with("get /repos/o/r/compare/main...h "),
        "{first}"
    );
    assert!(first.contains("accept: application/vnd.github.diff\r\n"));
    assert!(!first.contains("if-none-match"));
    // The second answer has no body: the diff read is the one kept.
    assert_eq!(api.diff("o/r", "main", "h").unwrap(), patch);
    let second = heads.recv().unwrap();
    assert!(second.contains("accept: application/vnd.github.diff\r\n"));
    assert!(second.contains("if-none-match: \"d1\"\r\n"), "{second}");
    let url = format!("{base}/repos/o/r/compare/main...h");
    assert!(etags.get(&url).is_none(), "the diff was kept as the JSON");
    assert_eq!(etags.get(&format!("{url}#diff")).unwrap().0, "\"d1\"");
}

/// A commit, and a comparison of two commits, named by full SHAs are read
/// once: asked again, the API answers what it read, and GitHub is asked
/// nothing. A diff of the same comparison is its own read.
#[test]
fn what_never_changes_is_asked_once() {
    let patch = "diff --git a/x b/x\n";
    let (base, heads) = github(vec![
        answer(commit(A)),
        answer(comparison()),
        answer(patch.into()),
    ]);
    let api = Api::new(&base, Tokens::given("t"));
    for _ in 0..2 {
        assert_eq!(api.commit("o/r", A).unwrap().sha, A);
        assert_eq!(api.merge_base("o/r", A, B).unwrap(), A);
        assert_eq!(api.diff("o/r", A, B).unwrap(), patch);
    }
    assert!(
        heads
            .recv()
            .unwrap()
            .starts_with(&format!("get /repos/o/r/commits/{A} "))
    );
    let compare = format!("get /repos/o/r/compare/{A}...{B}");
    assert!(
        heads
            .recv()
            .unwrap()
            .starts_with(&format!("{compare}?per_page=1 "))
    );
    assert!(heads.recv().unwrap().starts_with(&format!("{compare} ")));
    assert!(!asked_again(&heads), "GitHub was asked again");
}

/// What a name moves to, or what GitHub links to a commit, can change:
/// each is asked every time.
#[test]
fn what_moves_is_asked_every_time() {
    let (base, heads) = github(vec![answer(commit(A)), answer(commit(A))]);
    let api = Api::new(&base, Tokens::given("t"));
    api.commit("o/r", "main").unwrap();
    api.commit("o/r", "main").unwrap();
    assert_eq!(heads.iter().take(2).count(), 2);

    let full = format!("/repos/o/r/commits/{A}");
    let sha64 = "ab".repeat(32);
    for (path, never) in [
        (full.clone(), true),
        (format!("/repos/o/r/commits/{sha64}"), true),
        (format!("/repos/o/r/compare/{A}...{B}"), true),
        (
            format!("/repos/o/r/compare/{A}...{B}?per_page=100&page=2"),
            true,
        ),
        (format!("{full}?per_page=100&page=1"), true),
        (format!("{full}/check-runs?filter=all"), false),
        (format!("{full}/statuses"), false),
        (format!("{full}/pulls"), false),
        ("/repos/o/r/commits/main".into(), false),
        (format!("/repos/o/r/commits/{}", &A[..39]), false),
        (format!("/repos/o/r/commits/{}", A.to_uppercase()), false),
        (format!("/repos/o/r/compare/main...{B}"), false),
        (format!("/repos/o/r/compare/{A}..{B}"), false),
        (format!("/repos/o/r/compare/{A}...{B}...{A}"), false),
        (format!("/repos//r/commits/{A}"), false),
        (format!("/repos/o/r/git/commits/{A}"), false),
        (format!("/orgs/o/commits/{A}"), false),
    ] {
        assert_eq!(immutable(&path), never, "{path}");
    }
}

/// An API that stops at limits serves nothing it kept once it met one: a
/// read then fails with the limit, as one asked of GitHub would.
#[test]
fn what_was_kept_is_not_served_past_a_limit() {
    let limited = whole("403 Forbidden", r#"{"message":"x"}"#)
        .replacen("\r\n", "\r\nRetry-After: 30\r\n", 1)
        .leak();
    let (base, heads) = github(vec![answer(commit(A)), limited]);
    let api = Api::new(&base, Tokens::given("t")).stopping_at_limits();
    api.commit("o/r", A).unwrap();
    assert!(api.pull("o/r", 7).unwrap_err().limited());
    let err = api.commit("o/r", A).unwrap_err();
    assert!(err.limited() && err.unavailable, "{err}");
    assert_eq!(heads.iter().take(2).count(), 2);
}

/// What's kept is bounded: a body past the bound isn't kept, and one that
/// would take the kept past it starts them over.
#[test]
fn what_is_kept_stays_within_its_bound() {
    let kept = Immutable::default();
    let third = vec![b'x'; Immutable::MOST / 3];
    kept.keep("a".into(), third.clone());
    kept.keep("b".into(), third.clone());
    assert_eq!(kept.held().0, 2);
    kept.keep("c".into(), third.clone());
    assert_eq!(kept.held(), (1, 1 + third.len()));
    assert!(kept.get("a").is_none() && kept.get("c").is_some());
    kept.keep("big".into(), vec![b'x'; Immutable::MOST]);
    assert!(kept.get("big").is_none());
    assert!(kept.held().1 <= Immutable::MOST);
}

const SQUASH_ONLY: &str =
    r#"{"allow_squash_merge":true,"allow_merge_commit":false,"allow_rebase_merge":false}"#;
const MERGE_ONLY: &str =
    r#"{"allow_squash_merge":false,"allow_merge_commit":true,"allow_rebase_merge":false}"#;
const REBASE_ONLY: &str =
    r#"{"allow_squash_merge":false,"allow_merge_commit":false,"allow_rebase_merge":true}"#;

fn land_message() -> crate::train::Message {
    crate::train::Message::new("area: a change", 7, ["area: x"])
}

fn put_body(heads: &mpsc::Receiver<String>, path: &str) -> serde_json::Value {
    let req = heads.recv().unwrap();
    assert!(req.starts_with(&format!("put {path} ")), "{req}");
    serde_json::from_str(req.split("\r\n\r\n").last().unwrap()).unwrap()
}

/// Landing a train of PRs in the same repo reads `GET /repos/{repo}` once
/// for the pass; a second repo keeps its own methods.
#[test]
fn merge_methods_are_read_once_per_repo_in_a_pass() {
    use crate::train::{Forge, PrMerge};
    let (base, heads) = github(vec![
        whole("200 OK", SQUASH_ONLY).leak(),
        whole("200 OK", r#"{"merged":true}"#).leak(),
        whole("200 OK", r#"{"merged":true}"#).leak(),
        whole("200 OK", REBASE_ONLY).leak(),
        whole("200 OK", r#"{"merged":true}"#).leak(),
    ]);
    let api = Api::new(&base, Tokens::given("t"));
    let msg = land_message();
    assert_eq!(api.land("o/r", 7, "h1", &msg).unwrap(), PrMerge::Merged);
    assert_eq!(api.land("o/r", 8, "h2", &msg).unwrap(), PrMerge::Merged);
    assert_eq!(api.land("o/other", 9, "h3", &msg).unwrap(), PrMerge::Merged);

    assert!(heads.recv().unwrap().starts_with("get /repos/o/r "));
    assert_eq!(
        put_body(&heads, "/repos/o/r/pulls/7/merge")["merge_method"],
        "squash"
    );
    assert_eq!(
        put_body(&heads, "/repos/o/r/pulls/8/merge")["merge_method"],
        "squash"
    );
    assert!(heads.recv().unwrap().starts_with("get /repos/o/other "));
    assert_eq!(
        put_body(&heads, "/repos/o/other/pulls/9/merge")["merge_method"],
        "rebase"
    );
    assert!(!asked_again(&heads), "GitHub was asked again");
}

/// A 405 or 422 refusal naming the merge method drops the kept methods,
/// re-reads `GET /repos/{repo}`, and retries the merge with the new method.
#[test]
fn a_method_refusal_drops_kept_merge_methods_and_asks_again() {
    use crate::train::{Forge, PrMerge};
    let (base, heads) = github(vec![
        // PR 7: initial read caches squash_only, merge succeeds.
        whole("200 OK", SQUASH_ONLY).leak(),
        whole("200 OK", r#"{"merged":true}"#).leak(),
        // PR 8: uses kept squash -> 405 naming squash -> re-reads merge_only -> retries with merge.
        whole(
            "405 Method Not Allowed",
            r#"{"message":"Squash merges are not allowed on this repository."}"#,
        )
        .leak(),
        whole("200 OK", MERGE_ONLY).leak(),
        whole("200 OK", r#"{"merged":true}"#).leak(),
        // PR 9: uses newly kept merge_only without a GET.
        whole("200 OK", r#"{"merged":true}"#).leak(),
        // PR 10: uses kept merge -> 422 naming merge_method in errors -> re-reads rebase_only -> retries with rebase.
        whole(
            "422 Unprocessable Entity",
            r#"{"message":"Validation Failed","errors":[{"resource":"PullRequest","field":"merge_method","code":"invalid"}]}"#,
        )
        .leak(),
        whole("200 OK", REBASE_ONLY).leak(),
        whole("200 OK", r#"{"merged":true}"#).leak(),
    ]);
    let api = Api::new(&base, Tokens::given("t"));
    let msg = land_message();

    assert_eq!(api.land("o/r", 7, "h7", &msg).unwrap(), PrMerge::Merged);
    assert_eq!(api.land("o/r", 8, "h8", &msg).unwrap(), PrMerge::Merged);
    assert_eq!(api.land("o/r", 9, "h9", &msg).unwrap(), PrMerge::Merged);
    assert_eq!(api.land("o/r", 10, "h10", &msg).unwrap(), PrMerge::Merged);

    assert!(heads.recv().unwrap().starts_with("get /repos/o/r "));
    assert_eq!(
        put_body(&heads, "/repos/o/r/pulls/7/merge")["merge_method"],
        "squash"
    );
    assert_eq!(
        put_body(&heads, "/repos/o/r/pulls/8/merge")["merge_method"],
        "squash"
    );
    assert!(heads.recv().unwrap().starts_with("get /repos/o/r "));
    assert_eq!(
        put_body(&heads, "/repos/o/r/pulls/8/merge")["merge_method"],
        "merge"
    );
    assert_eq!(
        put_body(&heads, "/repos/o/r/pulls/9/merge")["merge_method"],
        "merge"
    );
    assert_eq!(
        put_body(&heads, "/repos/o/r/pulls/10/merge")["merge_method"],
        "merge"
    );
    assert!(heads.recv().unwrap().starts_with("get /repos/o/r "));
    let retry_rebase = put_body(&heads, "/repos/o/r/pulls/10/merge");
    assert_eq!(retry_rebase["merge_method"], "rebase");
    assert!(retry_rebase.get("commit_title").is_none());
    assert!(!asked_again(&heads), "GitHub was asked again");
}

/// Refusals that don't name the merge method keep the cached methods and
/// don't re-read; a method refusal whose re-read returns the same method
/// does not send a duplicate PUT.
#[test]
fn non_method_refusal_keeps_cache_and_unchanged_method_does_not_retry_put() {
    use crate::train::{Forge, PrMerge};
    let (base, heads) = github(vec![
        // PR 7 caches rebase_only.
        whole("200 OK", REBASE_ONLY).leak(),
        whole("200 OK", r#"{"merged":true}"#).leak(),
        // PR 8: 405 not naming the method -> refused without re-reading.
        whole(
            "405 Method Not Allowed",
            r#"{"message":"Pull Request is not mergeable"}"#,
        )
        .leak(),
        // PR 9: 409 conflict -> refused without re-reading.
        whole(
            "409 Conflict",
            r#"{"message":"Head branch was modified. Review and try the merge again."}"#,
        )
        .leak(),
        // PR 10: 422 naming rebase -> re-reads GET /repos/o/r, still rebase_only -> refused without a second PUT.
        whole(
            "422 Unprocessable Entity",
            r#"{"message":"This branch cannot be rebased due to conflicts"}"#,
        )
        .leak(),
        whole("200 OK", REBASE_ONLY).leak(),
    ]);
    let api = Api::new(&base, Tokens::given("t"));
    let msg = land_message();

    assert_eq!(api.land("o/r", 7, "h7", &msg).unwrap(), PrMerge::Merged);
    assert_eq!(
        api.land("o/r", 8, "h8", &msg).unwrap(),
        PrMerge::Refused("Pull Request is not mergeable".into())
    );
    assert_eq!(
        api.land("o/r", 9, "h9", &msg).unwrap(),
        PrMerge::Refused("Head branch was modified. Review and try the merge again.".into())
    );
    assert_eq!(
        api.land("o/r", 10, "h10", &msg).unwrap(),
        PrMerge::Refused("This branch cannot be rebased due to conflicts".into())
    );

    assert!(heads.recv().unwrap().starts_with("get /repos/o/r "));
    put_body(&heads, "/repos/o/r/pulls/7/merge");
    put_body(&heads, "/repos/o/r/pulls/8/merge");
    put_body(&heads, "/repos/o/r/pulls/9/merge");
    put_body(&heads, "/repos/o/r/pulls/10/merge");
    assert!(heads.recv().unwrap().starts_with("get /repos/o/r "));
    assert!(!asked_again(&heads), "GitHub was asked again");
}

/// Kept merge methods are not served once an API stopping at limits has met
/// one.
#[test]
fn kept_merge_methods_are_not_served_past_a_limit() {
    use crate::train::{Forge, PrMerge};
    let limited = whole("403 Forbidden", r#"{"message":"x"}"#)
        .replacen("\r\n", "\r\nRetry-After: 30\r\n", 1)
        .leak();
    let (base, heads) = github(vec![
        whole("200 OK", SQUASH_ONLY).leak(),
        whole("200 OK", r#"{"merged":true}"#).leak(),
        limited,
    ]);
    let api = Api::new(&base, Tokens::given("t")).stopping_at_limits();
    let msg = land_message();
    assert_eq!(api.land("o/r", 7, "h7", &msg).unwrap(), PrMerge::Merged);
    assert!(api.pull("o/r", 7).unwrap_err().limited());
    let err = api.land("o/r", 8, "h8", &msg).unwrap_err();
    assert!(err.limited() && err.unavailable, "{err}");
    assert_eq!(heads.iter().take(3).count(), 3);
    assert!(!asked_again(&heads), "GitHub was asked past a limit");
}
