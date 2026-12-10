//! GitHub's Actions OIDC keys, kept for the process as long as GitHub says
//! they may be: not asked again for every token checked, never given past
//! their age, and asked afresh at most once a [`FRESH_EVERY`].

use std::cell::Cell;
use std::time::{Duration, Instant};

use super::*;
use crate::api::actions::{FRESH_EVERY, Jwks, MOST, Published, max_age};
use crate::attest::Key;

fn key(kid: &str) -> Key {
    Key {
        kid: kid.into(),
        kty: "RSA".into(),
        n: "AQAB".into(),
        e: "AQAB".into(),
    }
}

fn kids(keys: &[Key]) -> Vec<&str> {
    keys.iter().map(|k| k.kid.as_str()).collect()
}

/// GitHub's answer to the keys, as `kids`, kept for `age`; each ask
/// counted in `asked`.
fn publishing<'a>(
    asked: &'a Cell<u32>,
    kids: &'a [&'a str],
    age: Duration,
) -> impl Fn() -> Result<Published, ApiError> + 'a {
    move || {
        asked.set(asked.get() + 1);
        Ok(Published {
            keys: kids.iter().map(|k| key(k)).collect(),
            max_age: age,
        })
    }
}

#[test]
fn a_responses_cache_control_says_how_long_its_keys_are_kept() {
    let secs = Duration::from_secs;
    for (said, kept) in [
        (Some("public, max-age=3600, must-revalidate"), secs(3600)),
        (Some("max-age=60"), secs(60)),
        (Some("Public, Max-Age=\"120\""), secs(120)),
        (Some("max-age=86400"), MOST),
        (Some("no-store, max-age=3600"), Duration::ZERO),
        (Some("max-age=3600, no-cache"), Duration::ZERO),
        (Some("public"), Duration::ZERO),
        (Some("max-age=soon"), Duration::ZERO),
        (None, Duration::ZERO),
    ] {
        assert_eq!(max_age(said), kept, "{said:?}");
    }
}

/// Every check of a token asked GitHub for its keys before: now they're
/// asked once, and kept until GitHub's max-age runs out.
#[test]
fn keys_are_asked_once_and_kept_for_their_age() {
    let jwks = Jwks::new();
    let asked = Cell::new(0);
    let ask = publishing(&asked, &["a"], Duration::from_secs(3600));
    let t0 = Instant::now();
    for later in [0, 1, 3599] {
        let got = jwks.keys(t0 + Duration::from_secs(later), &ask).unwrap();
        assert_eq!(kids(&got), ["a"]);
    }
    assert_eq!(asked.get(), 1);
    jwks.keys(t0 + Duration::from_secs(3600), &ask).unwrap();
    assert_eq!(asked.get(), 2);
}

/// GitHub not answering is never kept, and keys past their age aren't
/// given in its place: the check that asked fails, and the next asks again.
#[test]
fn an_error_is_never_kept_and_old_keys_never_stand_in_for_it() {
    let jwks = Jwks::new();
    let asked = Cell::new(0);
    let t0 = Instant::now();
    jwks.keys(t0, publishing(&asked, &["a"], Duration::from_secs(60)))
        .unwrap();
    let down = || -> Result<Published, ApiError> {
        asked.set(asked.get() + 1);
        Err(ApiError::new("GitHub is down"))
    };
    let later = t0 + Duration::from_secs(60);
    assert!(jwks.keys(later, down).is_err());
    assert!(jwks.keys(later, down).is_err());
    assert_eq!(asked.get(), 3);
    let got = jwks
        .keys(later, publishing(&asked, &["b"], Duration::from_secs(60)))
        .unwrap();
    assert_eq!(kids(&got), ["b"]);
}

/// Keys GitHub says not to keep are asked for each time, as they were.
#[test]
fn keys_github_says_not_to_keep_are_asked_each_time() {
    let jwks = Jwks::new();
    let asked = Cell::new(0);
    let ask = publishing(&asked, &["a"], Duration::ZERO);
    let t0 = Instant::now();
    jwks.keys(t0, &ask).unwrap();
    jwks.keys(t0, &ask).unwrap();
    assert_eq!(asked.get(), 2);
}

/// Asked afresh, the keys are GitHub's now, kept or not; asked afresh
/// again within [`FRESH_EVERY`], those just asked are as fresh, so a token
/// naming a key GitHub doesn't publish can't make every check ask again.
#[test]
fn fresh_keys_are_asked_for_at_most_once_a_minute() {
    let jwks = Jwks::new();
    let asked = Cell::new(0);
    let t0 = Instant::now();
    let hour = Duration::from_secs(3600);
    jwks.keys(t0, publishing(&asked, &["old"], hour)).unwrap();
    let rotated = publishing(&asked, &["old", "new"], hour);
    let at = t0 + FRESH_EVERY;
    assert_eq!(kids(&jwks.fresh(at, &rotated).unwrap()), ["old", "new"]);
    assert_eq!(asked.get(), 2);
    let soon = at + FRESH_EVERY - Duration::from_secs(1);
    assert_eq!(kids(&jwks.fresh(soon, &rotated).unwrap()), ["old", "new"]);
    assert_eq!(kids(&jwks.keys(soon, &rotated).unwrap()), ["old", "new"]);
    assert_eq!(asked.get(), 2);
    jwks.fresh(at + FRESH_EVERY, &rotated).unwrap();
    assert_eq!(asked.get(), 3);
}

/// The REST client reads GitHub's keys and their `Cache-Control`, so one
/// answer serves every check until its max-age runs out.
#[test]
fn the_api_keeps_the_keys_github_answers_for_their_max_age() {
    let body = r#"{"keys":[{"kid":"k1","kty":"RSA","n":"AQAB","e":"AQAB","use":"sig"}]}"#;
    let answer = |age: u64| -> &'static str {
        format!(
            "HTTP/1.1 200 OK\r\nCache-Control: public, max-age={age}, must-revalidate\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .leak()
    };
    let (base, heads) = github(vec![answer(3600), answer(3600)]);
    let api = Api::new(&base, Tokens::given("t"));
    let url = format!("{base}/.well-known/jwks");
    let jwks = Jwks::new();
    let t0 = Instant::now();
    for later in [0, 10, 3599] {
        let got = jwks
            .keys(t0 + Duration::from_secs(later), || api.published(&url))
            .unwrap();
        assert_eq!(kids(&got), ["k1"]);
    }
    let first = heads.recv().unwrap();
    assert!(first.starts_with("get /.well-known/jwks "), "{first}");
    assert!(!first.contains("authorization"), "{first}");
    assert!(heads.try_recv().is_err(), "the keys were asked again");
    jwks.keys(t0 + Duration::from_secs(3600), || api.published(&url))
        .unwrap();
    assert!(heads.recv().unwrap().starts_with("get /.well-known/jwks "));
}
