//! GitHub's rate limits: the wait each carries, cut to an hour, and an API
//! serving one pass that asks nothing after the first one it meets.
use super::*;
use crate::flow::Read as _;

#[test]
fn the_wait_is_retry_after_or_the_spent_primary_limits_reset() {
    use super::limit::asked;
    assert_eq!(asked(Some("60"), None, None, 1_000), Some(60));
    assert_eq!(asked(Some(" 7 "), Some("0"), Some("9000"), 1_000), Some(7));
    // The primary limit spent: until its reset, never before now.
    assert_eq!(asked(None, Some("0"), Some("1120"), 1_000), Some(120));
    assert_eq!(asked(None, Some("0"), Some("900"), 1_000), Some(0));
    // Neither, or neither a whole number of seconds: unknown.
    assert_eq!(asked(None, Some("12"), Some("1120"), 1_000), None);
    assert_eq!(asked(None, Some("0"), None, 1_000), None);
    assert_eq!(
        asked(Some("Wed, 21 Oct 2015 07:28:00 GMT"), None, None, 1_000),
        None
    );
    assert_eq!(asked(Some("-5"), None, None, 1_000), None);
}

#[test]
fn a_limit_carries_the_wait_github_asked_for_cut_to_an_hour() {
    let secondary = r#"{"message":"You have exceeded a secondary rate limit."}"#;
    let body = r#"{"message":"nope"}"#;
    let cases: Vec<(&str, ApiError, bool, Option<u64>)> = vec![
        (
            "403 secondary, Retry-After",
            error_with("403 Forbidden", "Retry-After: 60\r\n", body),
            true,
            Some(60),
        ),
        (
            "429, Retry-After past the bound",
            error_with("429 Too Many Requests", "Retry-After: 7200\r\n", body),
            true,
            Some(MAX_WAIT),
        ),
        (
            "403 secondary, Retry-After none",
            error_with("403 Forbidden", "Retry-After: 0\r\n", body),
            true,
            None,
        ),
        (
            "403 secondary, by its message alone",
            error_with("403 Forbidden", "", secondary),
            true,
            Some(60),
        ),
        (
            "403 secondary, Retry-After a date",
            error_with(
                "403 Forbidden",
                "Retry-After: Wed, 21 Oct 2015 07:28:00 GMT\r\n",
                body,
            ),
            true,
            Some(60),
        ),
        (
            "503 with Retry-After: unavailable, no limit",
            error_with("503 Service Unavailable", "Retry-After: 60\r\n", body),
            false,
            None,
        ),
        (
            "403 refusal",
            error_with("403 Forbidden", "X-RateLimit-Remaining: 4999\r\n", body),
            false,
            None,
        ),
    ];
    for (name, err, limited, wait) in cases {
        assert_eq!(err.limited(), limited, "{name}: {err}");
        assert_eq!(err.retry_after(), wait, "{name}: {err}");
    }
    // The primary limit spent: until its reset, a second's clock aside.
    let primary = || {
        let reset = crate::flow::jobs::now() + 120;
        &*format!("X-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: {reset}\r\n").leak()
    };
    let err = error_with("403 Forbidden", primary(), body);
    assert!(err.limited(), "{err}");
    assert!(
        err.retry_after().is_some_and(|s| (119..=120).contains(&s)),
        "{:?}",
        err.retry_after()
    );

    // GraphQL's, from the same headers.
    let gql = r#"{"errors":[{"type":"RATE_LIMITED","message":"m"}]}"#;
    let answer = format!(
        "HTTP/1.1 200 OK\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{gql}",
        primary(),
        gql.len()
    );
    let (base, _) = github(vec![answer.leak()]);
    let err = Api::new(&base, Tokens::given("t"))
        .snapshot("o/r", 7)
        .unwrap_err();
    assert!(err.limited(), "{err}");
    assert!(
        err.retry_after().is_some_and(|s| (119..=120).contains(&s)),
        "{:?}",
        err.retry_after()
    );
}

#[test]
fn an_api_serving_a_pass_asks_nothing_after_the_first_limit() {
    let limited = whole("403 Forbidden", r#"{"message":"x"}"#);
    let limited = limited
        .replacen("\r\n", "\r\nRetry-After: 30\r\n", 1)
        .leak();
    let (base, heads) = github(vec![limited, ok("\"e\"")]);
    let api = Api::new(&base, Tokens::given("t")).stopping_at_limits();
    assert!(api.limited().is_none());
    let first = api.pull("o/r", 7).unwrap_err();
    assert!(first.limited() && first.unavailable, "{first}");
    heads.recv().unwrap();
    // Every call after it, a write too, fails with it unasked.
    let later = api.pull("o/r", 8).unwrap_err();
    let wrote = crate::flow::Write::comment(&api, "o/r", 8, "hi").unwrap_err();
    for err in [&later, &wrote, &api.limited().unwrap()] {
        assert!(err.limited() && err.unavailable, "{err}");
        assert_eq!(err.retry_after(), Some(30), "{err}");
        assert!(err.to_string().contains("not asked"), "{err}");
    }
    assert!(
        heads
            .recv_timeout(std::time::Duration::from_millis(200))
            .is_err(),
        "GitHub was asked again after the limit"
    );

    // An API that doesn't serve a pass asks on.
    let limited = whole("403 Forbidden", r#"{"message":"x"}"#);
    let limited = limited
        .replacen("\r\n", "\r\nRetry-After: 30\r\n", 1)
        .leak();
    let (base, heads) = github(vec![limited, ok("\"e\"")]);
    let api = Api::new(&base, Tokens::given("t"));
    assert!(api.pull("o/r", 7).unwrap_err().limited());
    assert_eq!(api.pull("o/r", 7).unwrap().number, 7);
    assert_eq!(heads.iter().take(2).count(), 2);
    assert!(api.limited().is_none());
}

/// A GraphQL mutation GitHub answers with `RATE_LIMITED` meets the limit as
/// a query does: the API stops there, with the wait GitHub's headers give,
/// or a minute when they give none.
#[test]
fn a_mutation_that_meets_graphqls_limit_stops_the_api_too() {
    let gql = r#"{"errors":[{"type":"RATE_LIMITED","message":"m"}]}"#;
    let reset = crate::flow::jobs::now() + 120;
    for (headers, wait) in [
        (
            format!("X-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: {reset}\r\n"),
            119..=120,
        ),
        (String::new(), 60..=60),
    ] {
        let answer = format!(
            "HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{gql}",
            gql.len()
        );
        let (base, heads) = github(vec![answer.leak()]);
        let api = Api::new(&base, Tokens::given("t")).stopping_at_limits();
        let err = crate::flow::Write::resolve(&api, "o/r", 7, "T_1").unwrap_err();
        heads.recv().unwrap();
        assert!(err.limited() && err.unavailable, "{err}");
        assert!(
            err.retry_after().is_some_and(|s| wait.contains(&s)),
            "{headers:?}: {:?}",
            err.retry_after()
        );
        assert!(api.limited().is_some(), "the API went on past it");
    }
}
