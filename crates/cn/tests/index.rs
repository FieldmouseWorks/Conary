//! CLI integration tests for `cn index status|verify|rebuild|clear`,
//! `cn search`, `--index-dir` / `CONARY_INDEX_DIR`, and read-only ledger dirs.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

use conary_core::id::{CandidateId, ChangeId, CommitId, RevisionId, TreeId};
use conary_core::index::{DB, SCHEMA_VERSION, TAG};
use conary_core::op::{Actor, ActorKind, Body, Member};
use conary_core::{Store, log};

fn commit(c: &str) -> CommitId {
    c.repeat(40 / c.len()).parse().unwrap()
}

fn tree(c: &str) -> TreeId {
    c.repeat(40 / c.len()).parse().unwrap()
}

fn seed_ledger(dir: &Path) -> Store {
    let lock = log::Lock::take(dir).unwrap();
    let key = log::load_or_create_key(&log::key_path(dir)).unwrap();
    log::save_anchor(&lock, None, "c0").unwrap();
    let mut store = Store::open(lock, key, None).unwrap();

    let c1 = ChangeId::new().unwrap();
    let c2 = ChangeId::new().unwrap();
    let rev1 = RevisionId::new(&commit("1"), &commit("2"));
    let cand1 = CandidateId::new().unwrap();

    for body in [
        Body::Observe {
            change: c1,
            repo: "Org/Alpha".parse().unwrap(),
            pr: 10,
            author: Actor {
                kind: ActorKind::Agent,
                login: "alice".into(),
                id: Some(1),
                session: Some("sess-a".into()),
            },
        },
        Body::Intent {
            change: c1,
            summary: "index: add SQLite WAL ledger index".into(),
            body: "streams ops.jsonl and enables FTS5 intent search".into(),
            task: Some("Org/Alpha#42".into()),
        },
        Body::Revision {
            change: c1,
            base: commit("1"),
            head: commit("2"),
        },
        Body::Join {
            change: c1,
            revision: rev1,
            alone: false,
            raised: Vec::new(),
        },
        Body::Candidate {
            candidate: cand1,
            repo: "Org/Alpha".parse().unwrap(),
            trunk: "main".into(),
            base: commit("1"),
            changes: vec![Member {
                change: c1,
                revision: rev1,
            }],
            commit: commit("c"),
            tree: tree("d"),
            of: None,
        },
        Body::Observe {
            change: c2,
            repo: "Org/Beta".parse().unwrap(),
            pr: 20,
            author: Actor {
                kind: ActorKind::Person,
                login: "bob".into(),
                id: Some(2),
                session: None,
            },
        },
        Body::Intent {
            change: c2,
            summary: "docs: update standalone guide".into(),
            body: "covers cache and index directories".into(),
            task: Some("Org/Beta#7".into()),
        },
        Body::Close { change: c2 },
    ] {
        store.record(body).unwrap();
    }
    let head = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head, "a1").unwrap();
    store
}

fn cn(ledger: &Path, index_dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cn"))
        .arg("--ledger")
        .arg(ledger)
        .arg("--index-dir")
        .arg(index_dir)
        .args(args)
        .output()
        .unwrap()
}

fn json_ok(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "cn failed ({}):\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn cn_index_lifecycle_and_search() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let mut store = seed_ledger(&ledger);

    // 1. Before any index exists: status reports missing, verify fails.
    let st0 = json_ok(&cn(&ledger, &index_dir, &["index", "status", "--json"]));
    assert_eq!(st0["freshness"], "missing");

    let v0 = cn(&ledger, &index_dir, &["index", "verify", "--json"]);
    assert!(!v0.status.success());
    let v0_json: Value = serde_json::from_slice(&v0.stdout).unwrap();
    assert_eq!(v0_json["ok"], false);

    // 2. `cn log` builds the index in `--index-dir` (never tagging ledger root).
    let log_out = json_ok(&cn(&ledger, &index_dir, &["log"]));
    assert_eq!(log_out.as_array().unwrap().len(), 2);
    assert!(index_dir.join(DB).is_file());
    assert!(index_dir.join(TAG).is_file());
    assert!(!ledger.join(TAG).exists());

    // 3. `cn index status --json` and `cn index verify --json` report fresh & ok.
    let st1 = json_ok(&cn(&ledger, &index_dir, &["index", "status", "--json"]));
    assert_eq!(st1["freshness"], "fresh");
    assert_eq!(st1["user_version"], SCHEMA_VERSION);
    assert_eq!(st1["head_seq"], 8);
    assert_eq!(st1["changes"], 2);
    assert_eq!(st1["ops"], 8);
    assert_eq!(st1["candidates"], 1);
    assert!(st1["byte_offset"].as_u64().unwrap() > 0);
    assert!(st1["db_bytes"].as_u64().unwrap() > 0);

    let v1 = json_ok(&cn(&ledger, &index_dir, &["index", "verify", "--json"]));
    assert_eq!(v1["ok"], true);
    assert_eq!(v1["integrity_check"], "ok");
    assert_eq!(v1["prefix_ok"], true);
    assert_eq!(v1["head_ok"], true);
    assert_eq!(v1["anchor_ok"], true);

    // 4. `cn search` with filters, quoting safety, and --json / --human.
    let hits = json_ok(&cn(&ledger, &index_dir, &["search", "FTS5", "--json"]));
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert_eq!(hits[0]["pr"], 10);

    let beta_hits = json_ok(&cn(
        &ledger,
        &index_dir,
        &[
            "search", "index", "--repo", "org/beta", "--status", "closed", "--limit", "5", "--json",
        ],
    ));
    assert_eq!(beta_hits.as_array().unwrap().len(), 1);
    assert_eq!(beta_hits[0]["pr"], 20);

    // Tricky FTS5 punctuation does not error.
    let safe = json_ok(&cn(
        &ledger,
        &index_dir,
        &["search", "foo:bar \"unclosed AND ---", "--json"],
    ));
    assert!(safe.is_array());

    // Human mode output.
    let human = cn(&ledger, &index_dir, &["--human", "search", "SQLite"]);
    assert!(human.status.success());
    let human_text = String::from_utf8(human.stdout).unwrap();
    assert!(human_text.contains("Org/Alpha#10"), "{human_text}");

    // 5. Append an op -> status reports stale -> rebuild makes it fresh.
    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: "Org/Alpha".parse().unwrap(),
            pr: 30,
            author: Actor {
                kind: ActorKind::Person,
                login: "carol".into(),
                id: None,
                session: None,
            },
        })
        .unwrap();
    let st_stale = json_ok(&cn(&ledger, &index_dir, &["index", "status", "--json"]));
    assert_eq!(st_stale["freshness"], "stale");

    let rebuilt = json_ok(&cn(&ledger, &index_dir, &["index", "rebuild", "--json"]));
    assert_eq!(rebuilt["freshness"], "fresh");
    assert_eq!(rebuilt["changes"], 3);
    assert_eq!(rebuilt["ops"], 9);

    // 6. Corrupt DB -> verify fails, then `cn search` self-heals cleanly.
    fs::write(index_dir.join(DB), b"corrupt sqlite bytes").unwrap();
    let v_bad = cn(&ledger, &index_dir, &["index", "verify", "--json"]);
    assert!(!v_bad.status.success());
    let healed = json_ok(&cn(&ledger, &index_dir, &["search", "FTS5", "--json"]));
    assert_eq!(healed.as_array().unwrap().len(), 1);

    // 7. `cn index clear --json` removes DB and sidecars.
    let cleared = json_ok(&cn(&ledger, &index_dir, &["index", "clear", "--json"]));
    assert_eq!(cleared["removed"], true);
    assert!(!index_dir.join(DB).exists());
    let st_after = json_ok(&cn(&ledger, &index_dir, &["index", "status", "--json"]));
    assert_eq!(st_after["freshness"], "missing");
}

#[test]
fn cn_reads_read_only_ledger_dir_using_conary_index_dir_env() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("ledger");
    let index_dir = dir.path().join("private-index");
    let _store = seed_ledger(&ledger);

    // Make the ledger directory read-only so any write attempt there fails.
    fs::set_permissions(&ledger, Permissions::from_mode(0o555)).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_cn"))
        .arg("--ledger")
        .arg(&ledger)
        .env("CONARY_INDEX_DIR", &index_dir)
        .args(["search", "SQLite", "--json"])
        .output()
        .unwrap();

    // Restore permissions before assertions so TempDir cleanup succeeds.
    fs::set_permissions(&ledger, Permissions::from_mode(0o755)).unwrap();

    let hits = json_ok(&output);
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert!(index_dir.join(DB).is_file());
    assert!(index_dir.join(TAG).is_file());
}
