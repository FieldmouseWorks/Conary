//! `cn ledger rotate|segments` and `cn verify [--full]` over a ledger whose
//! log is sealed into segments, against a GitHub on localhost.

use std::fs;
use std::path::Path;

use serde_json::Value;

use conary_core::id::ChangeId;
use conary_core::log;
use conary_core::op::{Actor, ActorKind, Body};
use conary_github::{Api, Tokens, anchor};

// Shared with `sync.rs`, which uses the rest of it.
#[allow(dead_code)]
#[path = "support/github.rs"]
mod hub;
use hub::{ANCHOR, cn, ledger};

/// Records `prs` as a writer does, against the anchor at `url`, and moves
/// the anchor on to them.
fn write(dir: &Path, url: &str, prs: std::ops::RangeInclusive<u64>) {
    let api = Api::new(url, Tokens::given("a token"));
    let key = log::load_signing_key(&log::key_path(dir)).unwrap();
    let mut a = anchor::open(dir, key, &api, ANCHOR).unwrap();
    for pr in prs {
        a.store
            .record(Body::Observe {
                change: ChangeId::new().unwrap(),
                repo: "o/r".parse().unwrap(),
                pr,
                author: Actor {
                    kind: ActorKind::Person,
                    login: "someone".into(),
                    id: None,
                    session: None,
                },
            })
            .unwrap();
    }
    a.publish(&api).unwrap();
}

fn json(out: &std::process::Output) -> Value {
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The log as one file: the segments, in name order, decompressed, then
/// the active log.
fn rolled_back(dir: &Path) -> Vec<u8> {
    let mut names: Vec<_> = fs::read_dir(dir.join("segments"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "zst"))
        .collect();
    names.sort();
    let mut bytes = Vec::new();
    for name in names {
        zstd_decode(&name, &mut bytes);
    }
    bytes.extend(fs::read(dir.join("ops.jsonl")).unwrap());
    bytes
}

fn zstd_decode(path: &Path, into: &mut Vec<u8>) {
    into.extend(zstd::decode_all(fs::File::open(path).unwrap()).unwrap());
}

#[test]
fn rotate_seals_the_active_log_and_verify_checks_it_all() {
    let url = hub::github(&[]);
    let dir = ledger(&url);
    let dir = dir.path();

    // Nothing to seal yet.
    let none = json(&cn(dir, &url, &["ledger", "rotate"]));
    assert_eq!(none["segment"], Value::Null);
    assert_eq!(
        json(&cn(dir, &url, &["ledger", "segments"]))["segments"],
        serde_json::json!([])
    );

    write(dir, &url, 1..=3);
    let before = fs::read(dir.join("ops.jsonl")).unwrap();
    let sealed = json(&cn(dir, &url, &["ledger", "rotate"]));
    assert_eq!(sealed["segment"]["first_seq"], 1);
    assert_eq!(sealed["segment"]["last_seq"], 3);
    assert_eq!(
        sealed["checkpoint"],
        "checkpoints/ckpt-000000000003.json.zst"
    );
    assert!(fs::read(dir.join("ops.jsonl")).unwrap().is_empty());
    assert_eq!(rolled_back(dir), before);

    write(dir, &url, 4..=5);
    json(&cn(dir, &url, &["ledger", "rotate"]));
    write(dir, &url, 6..=6);
    let listed = json(&cn(dir, &url, &["ledger", "segments"]));
    let segments = listed["segments"].as_array().unwrap();
    assert_eq!(segments.len(), 2);
    assert_eq!(
        segments[1]["segment"]["file"],
        "segments/ops-000000000004-000000000005.jsonl.zst"
    );
    assert_eq!(
        segments[1]["checkpoint"],
        "checkpoints/ckpt-000000000005.json.zst"
    );
    assert_eq!(listed["active"]["after"], 5);

    let fast = json(&cn(dir, &url, &["verify"]));
    assert_eq!(
        (
            fast["ops"].clone(),
            fast["read"].clone(),
            fast["full"].clone()
        ),
        (6.into(), 1.into(), false.into())
    );
    let full = json(&cn(dir, &url, &["verify", "--full"]));
    assert_eq!(
        (
            full["ops"].clone(),
            full["read"].clone(),
            full["segments"].clone()
        ),
        (6.into(), 6.into(), 2.into())
    );

    // An op in a sealed segment changed: the full check finds it.
    let segment = dir.join("segments/ops-000000000001-000000000003.jsonl.zst");
    let mut bytes = Vec::new();
    zstd_decode(&segment, &mut bytes);
    let text = String::from_utf8(bytes)
        .unwrap()
        .replacen("\"pr\":2", "\"pr\":7", 1);
    fs::write(&segment, zstd::encode_all(text.as_bytes(), 3).unwrap()).unwrap();
    assert!(!cn(dir, &url, &["verify", "--full"]).status.success());
    json(&cn(dir, &url, &["verify"]));
}
