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

#[test]
fn cn_reads_a_rotated_read_only_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let mut store = seed_ledger(&ledger);
    store.rotate().unwrap().unwrap();
    // One op after the segment, in the year 2100.
    let later = 4_102_444_800_000;
    store
        .record_at(
            Body::Observe {
                change: ChangeId::new().unwrap(),
                repo: "Org/Gamma".parse().unwrap(),
                pr: 30,
                author: Actor {
                    kind: ActorKind::Person,
                    login: "carol".into(),
                    id: Some(3),
                    session: None,
                },
            },
            later,
        )
        .unwrap();
    let head = store.head();
    log::save_anchor(store.writer().unwrap().lock(), head, "a2").unwrap();
    drop(store);
    let dirs = [
        ledger.join("segments"),
        ledger.join("checkpoints"),
        ledger.clone(),
    ];
    for d in &dirs {
        fs::set_permissions(d, Permissions::from_mode(0o555)).unwrap();
    }

    let log_out = cn(&ledger, &index_dir, &["log"]);
    let hits = cn(&ledger, &index_dir, &["search", "FTS5", "--json"]);
    let verified = cn(&ledger, &index_dir, &["index", "verify", "--json"]);
    let before = cn(
        &ledger,
        &index_dir,
        &["at", &(later - 1).to_string(), "log"],
    );
    let at = cn(&ledger, &index_dir, &["at", &later.to_string(), "log"]);

    // Restore permissions before assertions so TempDir cleanup succeeds.
    for d in dirs.iter().rev() {
        fs::set_permissions(d, Permissions::from_mode(0o755)).unwrap();
    }
    assert_eq!(json_ok(&log_out).as_array().unwrap().len(), 3);
    assert_eq!(json_ok(&hits).as_array().unwrap().len(), 1);
    assert_eq!(json_ok(&verified)["ok"], true);
    // Read from the checkpoint, then the active log.
    assert_eq!(json_ok(&before).as_array().unwrap().len(), 2);
    assert_eq!(json_ok(&at).as_array().unwrap().len(), 3);
}

/// Minimal mock GitHub HTTP server answering commit tree, commit pulls, and
/// empty check-runs so `cn gate-reuse covers` exercises candidate lookup.
fn spawn_gate_reuse_api(tree_sha: String) -> std::net::SocketAddr {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let path = request_line.split_whitespace().nth(1).unwrap_or("/");
            loop {
                let mut hdr = String::new();
                if reader.read_line(&mut hdr).unwrap_or(0) == 0 || hdr == "\r\n" || hdr == "\n" {
                    break;
                }
            }
            let body = if path.contains("/git/commits/") {
                format!(r#"{{"tree":{{"sha":"{tree_sha}"}}}}"#)
            } else if path.contains("/check-runs") {
                r#"{"total_count":0,"check_runs":[]}"#.to_owned()
            } else {
                "[]".to_owned()
            };
            let mut stream = stream;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    addr
}

#[test]
fn cn_gate_reuse_uses_default_index_and_falls_back_when_unwritable() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("ledger");
    let _store = seed_ledger(&ledger);
    let tree_sha = "d".repeat(40);
    let push_sha = "9".repeat(40);
    let api_addr = spawn_gate_reuse_api(tree_sha.clone());

    let cfg_path = dir.path().join("gate-reuse.json");
    fs::write(
        &cfg_path,
        serde_json::json!({
            "listen": "127.0.0.1:8091",
            "repos": ["Org/Alpha"],
            "token_command": "printf token",
            "signer": "example/ci/.github/workflows/gate.yml",
            "api": format!("http://{api_addr}"),
        })
        .to_string(),
    )
    .unwrap();

    let run_covers = |extra_env: &[(&str, &Path)]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cn"));
        cmd.arg("--ledger")
            .arg(&ledger)
            .args(["gate-reuse", "covers", "--config"])
            .arg(&cfg_path)
            .args([
                "--repo",
                "Org/Alpha",
                "--commit",
                &push_sha,
                "--tree",
                &tree_sha,
                "--checks",
                "crates",
            ])
            .env_remove("CONARY_INDEX_DIR")
            .env_remove("CACHE_DIRECTORY")
            .env_remove("CONARY_GATE_REUSE_CONFIG");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    };

    // 1. With neither --index-dir nor CACHE_DIRECTORY set, cn gate-reuse covers
    //    uses the resolved default index directory (`<ledger>/index`) and finds
    //    the candidate commit (2 commits checked: candidate + push commit).
    let default_index = ledger.join("index");
    assert!(!default_index.exists());
    let ans1 = json_ok(&run_covers(&[]));
    assert_eq!(ans1["evidence"], "miss", "{ans1}");
    assert!(
        ans1["why"]
            .as_str()
            .unwrap()
            .contains("2 commits of this tree"),
        "expected candidate from default index to be included: {ans1}"
    );
    assert!(default_index.join(DB).is_file());
    assert!(default_index.join(TAG).is_file());

    // 2. When the default index directory is unavailable/unwritable (blocked
    //    CACHE_DIRECTORY), cn gate-reuse covers falls back gracefully to
    //    reader::read and still returns the exact same 2-commit lookup result.
    fs::remove_dir_all(&default_index).unwrap();
    let blocked_cache = dir.path().join("blocked-cache");
    fs::write(&blocked_cache, b"not-a-dir").unwrap();
    let out2 = run_covers(&[("CACHE_DIRECTORY", &blocked_cache)]);
    let ans2 = json_ok(&out2);
    assert_eq!(ans2["evidence"], "miss", "{ans2}");
    assert!(
        ans2["why"]
            .as_str()
            .unwrap()
            .contains("2 commits of this tree"),
        "expected fallback reader::read to find candidate commit: {ans2}"
    );
    assert!(!default_index.exists());

    // 3. Explicit --index-dir pointing to an unwritable parent is NOT masked
    //    (reports unknown because the ledger index could not be opened).
    let locked_parent = dir.path().join("locked");
    fs::create_dir(&locked_parent).unwrap();
    fs::set_permissions(&locked_parent, Permissions::from_mode(0o555)).unwrap();
    let blocked_index = locked_parent.join("index");
    let out3 = run_covers(&[("CONARY_INDEX_DIR", &blocked_index)]);
    fs::set_permissions(&locked_parent, Permissions::from_mode(0o755)).unwrap();
    let ans3 = json_ok(&out3);
    assert_eq!(ans3["evidence"], "unknown", "{ans3}");
    assert!(
        ans3["why"]
            .as_str()
            .unwrap()
            .contains("the ledger can't be read"),
        "expected explicit unwritable index dir to surface error: {ans3}"
    );

    // 4. Real ops.jsonl corruption is NEVER masked by the fallback.
    let log_file = log::log_path(&ledger);
    let mut text = fs::read_to_string(&log_file).unwrap();
    text.push_str("corrupt-line\n");
    fs::write(&log_file, text).unwrap();
    let ans4 = json_ok(&run_covers(&[]));
    assert_eq!(ans4["evidence"], "unknown", "{ans4}");
    assert!(
        ans4["why"].as_str().unwrap().contains("op log line"),
        "expected corrupt ops.jsonl to surface error: {ans4}"
    );
}

#[test]
fn cn_search_uses_per_user_cache_dir_for_read_only_same_uid_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("ledger");
    let xdg_cache = dir.path().join("xdg-cache");
    let _store = seed_ledger(&ledger);

    // Same-UID read-only ledger directory with no existing `index` child:
    // default resolution must fall through to `$XDG_CACHE_HOME/conary/index/<hash>`.
    fs::set_permissions(&ledger, Permissions::from_mode(0o500)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cn"))
        .arg("--ledger")
        .arg(&ledger)
        .args(["search", "SQLite"])
        .env_remove("CONARY_INDEX_DIR")
        .env_remove("CACHE_DIRECTORY")
        .env("XDG_CACHE_HOME", &xdg_cache)
        .output()
        .unwrap();
    // Restore permissions before assertions so TempDir cleanup always succeeds.
    fs::set_permissions(&ledger, Permissions::from_mode(0o755)).unwrap();

    let hits = json_ok(&output);
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert!(
        !ledger.join("index").exists(),
        "read-only ledger should not have a local index child"
    );
    let cache_root = xdg_cache.join("conary").join("index");
    let entries: Vec<_> = fs::read_dir(&cache_root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "expected one hashed per-user index dir");
    assert!(entries[0].join(DB).is_file());
    assert!(entries[0].join(TAG).is_file());

    // Conversely, if a writable `ledger/index` child already exists inside a
    // read-only ledger dir, default resolution keeps using `ledger/index`.
    let local_index = ledger.join("index");
    fs::create_dir_all(&local_index).unwrap();
    fs::set_permissions(&ledger, Permissions::from_mode(0o500)).unwrap();
    let output_local = Command::new(env!("CARGO_BIN_EXE_cn"))
        .arg("--ledger")
        .arg(&ledger)
        .args(["search", "SQLite"])
        .env_remove("CONARY_INDEX_DIR")
        .env_remove("CACHE_DIRECTORY")
        .env("XDG_CACHE_HOME", &xdg_cache)
        .output()
        .unwrap();
    fs::set_permissions(&ledger, Permissions::from_mode(0o755)).unwrap();
    let hits_local = json_ok(&output_local);
    assert_eq!(hits_local.as_array().unwrap().len(), 1);
    assert!(local_index.join(DB).is_file());
    assert!(local_index.join(TAG).is_file());
}

#[test]
fn cn_index_clear_fails_when_index_dir_is_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let _store = seed_ledger(&ledger);

    let rebuilt = cn(&ledger, &index_dir, &["index", "rebuild"]);
    assert!(rebuilt.status.success());
    assert!(index_dir.join(DB).is_file());

    fs::set_permissions(&index_dir, Permissions::from_mode(0o500)).unwrap();
    let cleared = cn(&ledger, &index_dir, &["index", "clear"]);
    fs::set_permissions(&index_dir, Permissions::from_mode(0o755)).unwrap();

    assert!(
        !cleared.status.success(),
        "cn index clear must fail when index dir is read-only; stdout={}",
        String::from_utf8_lossy(&cleared.stdout)
    );
    assert!(
        index_dir.join(DB).is_file(),
        "ledger-index.db should remain on disk after failed clear"
    );
}

#[test]
fn cn_index_rebuild_recovers_missing_corrupt_and_existing_index() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let _store = seed_ledger(&ledger);

    // 1. Missing index.
    assert!(!index_dir.exists());
    let st1 = json_ok(&cn(&ledger, &index_dir, &["index", "rebuild"]));
    assert_eq!(st1["freshness"], "fresh");
    assert!(index_dir.join(DB).is_file());
    assert!(index_dir.join(TAG).is_file());
    let v1 = json_ok(&cn(&ledger, &index_dir, &["index", "verify"]));
    assert_eq!(v1["ok"], true);

    // 2. Corrupt index DB.
    fs::write(index_dir.join(DB), b"corrupt-sqlite-bytes").unwrap();
    let st2 = json_ok(&cn(&ledger, &index_dir, &["index", "rebuild"]));
    assert_eq!(st2["freshness"], "fresh");
    let v2 = json_ok(&cn(&ledger, &index_dir, &["index", "verify"]));
    assert_eq!(v2["ok"], true);

    // 3. Existing fresh index.
    let st3 = json_ok(&cn(&ledger, &index_dir, &["index", "rebuild"]));
    assert_eq!(st3["freshness"], "fresh");
    let v3 = json_ok(&cn(&ledger, &index_dir, &["index", "verify"]));
    assert_eq!(v3["ok"], true);
}

#[test]
fn cn_train_show_propagates_indexed_change_lookup_error_instead_of_pr_zero() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("ledger");
    let index_dir = dir.path().join("index");
    let _store = seed_ledger(&ledger);

    // Build a fresh index and confirm `cn train show` succeeds with PR 10.
    let st = json_ok(&cn(&ledger, &index_dir, &["index", "rebuild"]));
    assert_eq!(st["freshness"], "fresh");
    let before = json_ok(&cn(&ledger, &index_dir, &["train", "show", "Org/Alpha"]));
    assert_eq!(before["candidates"][0]["prs"], serde_json::json!([10]));

    // Corrupt only `author_json` inside the `changes` row in place (same byte
    // length, leaving `meta`, `trains`, and `candidates` intact) so
    // `LedgerIndex::open`, `idx.train`, and `idx.candidate` all succeed while
    // `idx.change` fails with a decode error.
    let needle = br#""login":"alice""#;
    let corrupt = br#""login":!!!!!!! "#;
    assert_eq!(needle.len(), corrupt.len() - 1);
    let corrupt = &corrupt[..needle.len()];
    let db_path = index_dir.join(DB);
    let mut bytes = fs::read(&db_path).unwrap();
    let mut replaced = 0usize;
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            bytes[i..i + needle.len()].copy_from_slice(corrupt);
            replaced += 1;
            i += needle.len();
        } else {
            i += 1;
        }
    }
    assert!(replaced > 0, "expected author_json in ledger-index.db");
    fs::write(&db_path, &bytes).unwrap();

    // Make `ops.jsonl` unreadable without changing its `(dev, ino, len, mtime)`
    // stamp so `LedgerIndex::open`, `idx.train`, and `idx.candidate` all
    // succeed from the fresh index, while `idx.change` hits the corrupted
    // `changes` row and fails when attempting to rebuild from `ops.jsonl`.
    let log_path = log::log_path(&ledger);
    fs::set_permissions(&log_path, Permissions::from_mode(0o000)).unwrap();
    let json_out = cn(&ledger, &index_dir, &["train", "show", "Org/Alpha"]);
    // Restore the corrupted DB snapshot before testing `--human` so both paths
    // pass `open()`, `train()`, and `candidate()` and fail inside `idx.change()`.
    fs::write(&db_path, &bytes).unwrap();
    let human_out = cn(
        &ledger,
        &index_dir,
        &["--human", "train", "show", "Org/Alpha"],
    );
    fs::set_permissions(&log_path, Permissions::from_mode(0o644)).unwrap();

    // JSON output must fail and propagate the error instead of emitting PR 0.
    assert!(
        !json_out.status.success(),
        "cn train show must fail on indexed change lookup error; stdout={}",
        String::from_utf8_lossy(&json_out.stdout)
    );
    assert!(json_out.stdout.is_empty());
    let json_err = String::from_utf8_lossy(&json_out.stderr);
    assert!(
        !json_err.is_empty(),
        "expected error message in stderr for failed cn train show"
    );

    // Human output must also fail and propagate the error instead of `#0`.
    assert!(
        !human_out.status.success(),
        "cn --human train show must fail on indexed change lookup error; stdout={}",
        String::from_utf8_lossy(&human_out.stdout)
    );
    assert!(human_out.stdout.is_empty());
    let human_err = String::from_utf8_lossy(&human_out.stderr);
    assert!(
        !human_err.is_empty(),
        "expected error message in stderr for failed cn --human train show"
    );
}
