//! Asking for GitHub's keys: once a token needs them, and afresh once when
//! a token names a key the kept ones don't have.

use std::cell::Cell;

use serde_json::json;

use super::{Keyring, verified};
use crate::api::ApiError;
use crate::attest::testing::{claims, key, statement, token, token_with};
use crate::attest::{Actions, Artifact, Job, Key};

/// GitHub's Actions as far as its keys: `kept` as [`Actions::keys`] keeps
/// them, `now` as it publishes them this moment, each ask counted.
struct Published {
    kept: Vec<Key>,
    now: Vec<Key>,
    asked: Cell<u32>,
    asked_fresh: Cell<u32>,
}

impl Published {
    fn new(kept: Vec<Key>, now: Vec<Key>) -> Self {
        Self {
            kept,
            now,
            asked: Cell::new(0),
            asked_fresh: Cell::new(0),
        }
    }
}

impl Actions for Published {
    fn job(&self, _: &str, _: u64) -> Result<Option<Job>, ApiError> {
        unreachable!("only keys are asked")
    }
    fn artifacts(&self, _: &str, _: u64) -> Result<Vec<Artifact>, ApiError> {
        unreachable!("only keys are asked")
    }
    fn artifact(&self, _: &str, _: u64) -> Result<Vec<u8>, ApiError> {
        unreachable!("only keys are asked")
    }
    fn keys(&self) -> Result<Vec<Key>, ApiError> {
        self.asked.set(self.asked.get() + 1);
        Ok(self.kept.clone())
    }
    fn fresh_keys(&self) -> Result<Vec<Key>, ApiError> {
        self.asked_fresh.set(self.asked_fresh.get() + 1);
        Ok(self.now.clone())
    }
}

/// A key GitHub published before it rotated to the test key.
fn retired() -> Key {
    Key {
        kid: "retired".into(),
        ..key()
    }
}

fn signed() -> String {
    let s = statement(&"c".repeat(40), &"t".repeat(40), "pass");
    token(&claims("o/r", &"c".repeat(40), 1, &s))
}

/// The kept keys check every token they have the key for: one ask, however
/// many tokens, and none afresh.
#[test]
fn kept_keys_that_name_the_tokens_key_are_asked_for_once() {
    let github = Published::new(vec![key()], vec![key()]);
    let mut keys = Keyring::new(&github);
    let token = signed();
    for _ in 0..3 {
        assert!(verified(&token, keys.for_token(&token).unwrap()).is_ok());
    }
    assert_eq!((github.asked.get(), github.asked_fresh.get()), (1, 0));
}

/// A token signed with the key GitHub just rotated to, which the kept keys
/// predate: the keys are asked afresh, and the token holds by them.
#[test]
fn a_token_naming_a_key_the_kept_ones_lack_asks_for_them_afresh() {
    let github = Published::new(vec![retired()], vec![retired(), key()]);
    let mut keys = Keyring::new(&github);
    let token = signed();
    assert!(verified(&token, keys.for_token(&token).unwrap()).is_ok());
    assert!(verified(&token, keys.for_token(&token).unwrap()).is_ok());
    assert_eq!((github.asked.get(), github.asked_fresh.get()), (1, 1));
}

/// A token naming a key GitHub doesn't publish costs one fresh ask in a
/// check, however many such tokens it reads, and is refused.
#[test]
fn a_key_github_doesnt_publish_is_asked_for_afresh_once() {
    let github = Published::new(vec![key()], vec![key()]);
    let mut keys = Keyring::new(&github);
    let forged = token_with(
        &json!({"alg": "RS256", "kid": "nobody's", "typ": "JWT"}),
        &json!({}),
    );
    for _ in 0..3 {
        let why = verified(&forged, keys.for_token(&forged).unwrap()).unwrap_err();
        assert!(why.contains("isn't one GitHub publishes"), "{why}");
    }
    assert_eq!((github.asked.get(), github.asked_fresh.get()), (1, 1));
}

/// A file with no token asks GitHub nothing: its check refuses it as it
/// reads it.
#[test]
fn a_file_with_no_token_asks_for_no_keys() {
    let github = Published::new(vec![key()], vec![key()]);
    let mut keys = Keyring::new(&github);
    assert!(keys.for_file(b"no statement here").unwrap().is_empty());
    assert_eq!((github.asked.get(), github.asked_fresh.get()), (0, 0));
}
