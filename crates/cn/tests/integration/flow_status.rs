//! `cn flow status` answers from the data directory and the configuration
//! alone: no daemon, GitHub or token, and not kept off by a pass that holds
//! the repository's lock.
use std::process::Command;

mod ledger_unavailable;
mod ledger_unread;

#[test]
fn status_needs_nothing_but_the_data_directory_and_configuration() {
    let data = tempfile::tempdir().unwrap();
    let dir = data.path().join("flow/owner/repo");
    std::fs::create_dir_all(&dir).unwrap();
    // A pass in progress holds the repository's lock throughout.
    let lock = std::fs::File::create(dir.join("lock")).unwrap();
    lock.try_lock().unwrap();
    std::fs::write(
        dir.join("pause"),
        r#"{"scope":"repository","reason":"moving the machine","at":7}"#,
    )
    .unwrap();
    let config = data.path().join("flow.json");
    std::fs::write(&config, r#"{"plugins":{"fix":"/bin/true"}}"#).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["flow", "status", "Owner/Repo", "--data"])
        .arg(data.path())
        .arg("--config")
        .arg(&config)
        .env_clear()
        .env("GITHUB_API_URL", "http://127.0.0.1:1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    // No pass has read the open PRs yet, so the switches hold none.
    assert_eq!(status["read_at"], serde_json::Value::Null);
    let switches: Vec<_> = status["switches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            assert_eq!(s["prs"], serde_json::json!([]));
            (
                s["switch"].as_str().unwrap().to_string(),
                s["kind"].as_str().map(String::from),
            )
        })
        .collect();
    let named = |s: &str, kind: Option<&str>| (s.to_string(), kind.map(String::from));
    assert_eq!(
        switches,
        [
            named("pause", None),
            named("no_plugin", Some("judge")),
            named("no_plugin", Some("proof")),
            named("no_plugin", Some("job")),
            named("train_off", None),
            named("no_people", None),
            named("no_evidence", None),
        ]
    );
    assert_eq!(status["switches"][0]["reason"], "moving the machine");
    assert_eq!(status["switches"][0]["at"], 7);
}

/// Each open PR's wait, with its stage, since when and when it's overdue,
/// and the owner request it's listed for by its subject key, as the last
/// pass saved them: what burrow's stall watchdog and owner issue read.
#[test]
fn status_prints_each_prs_overdue_wait_and_owner_listing() {
    use conary_github::flow::*;
    let data = tempfile::tempdir().unwrap();
    let repo: conary_core::op::Repo = "Owner/Repo".parse().unwrap();
    let next = |stage, step| Next {
        stage,
        step,
        description: String::new(),
        wait_until: None,
        overdue_at: None,
        queued: None,
        proof: None,
        deadline: None,
        wait_on: None,
        on_usage: false,
        owner_notice: None,
        switches: Vec::new(),
        priority: Level::default(),
        degraded: Vec::new(),
        recovery: None,
        owner: None,
    };
    // PR 3 waits on review, overdue since 1600.
    let overdue = Record {
        memory: Memory {
            wait: Some(Wait {
                head: "a".repeat(40),
                base: "b".repeat(40),
                stage: Stage::Review,
                description: "Waiting for review".into(),
                failure: None,
                since: 1000,
                due: 1600,
            }),
            ..Default::default()
        },
        decision: Some(Next {
            overdue_at: Some(1600),
            wait_on: Some(WaitOn::Steward),
            ..next(Stage::Review, Step::Wait { until: None })
        }),
        ..Default::default()
    };
    // PR 5 is an outside contribution listed for the owner.
    let key = Subject {
        door: Door::Outside,
        repo: "Owner/Repo".into(),
        pr: 5,
        scope: "intent".into(),
    };
    let listed = Record {
        decision: Some(Next {
            owner: Some(Request {
                key,
                since: 1200,
                prs: [5].into(),
                marker: None,
                reason: None,
                listed: true,
            }),
            ..next(Stage::Owner, Step::ListOwner(Door::Outside))
        }),
        ..Default::default()
    };
    // PR 7 has been open past a day: a notice in the owner's digest.
    let notice = Record {
        decision: Some(Next {
            owner_notice: Some(OwnerNotice::OpenOverDay),
            ..next(Stage::Review, Step::Wait { until: None })
        }),
        ..Default::default()
    };
    {
        let store = Data::open(data.path(), &repo).unwrap();
        store.save(3, &overdue).unwrap();
        store.save(5, &listed).unwrap();
        store.save(7, &notice).unwrap();
    }
    std::fs::write(
        data.path().join("flow/owner/repo/open"),
        r#"{"at":2000,"prs":[3,5,7]}"#,
    )
    .unwrap();
    let config = data.path().join("flow.json");
    std::fs::write(&config, r#"{"plugins":{}}"#).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["flow", "status", "Owner/Repo", "--data"])
        .arg(data.path())
        .arg("--config")
        .arg(&config)
        .env_clear()
        .env("GITHUB_API_URL", "http://127.0.0.1:1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        status["prs"],
        serde_json::json!([
            {"pr": 3, "wait": {"stage": "review", "wait_on": "Steward", "since": 1000, "due": 1600}},
            {"pr": 5, "owner": {
                "key": {"door": "outside", "repo": "Owner/Repo", "pr": 5, "scope": "intent"},
                "since": 1200,
            }},
            {"pr": 7, "notice": "OpenOverDay"},
        ]),
        "{status}"
    );
}

/// A producer keys file that doesn't read stops only what needs a
/// producer's word: the configuration still loads, and status answers.
#[test]
fn status_answers_when_the_producer_keys_file_doesnt_read() {
    let data = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(data.path().join("flow/owner/repo")).unwrap();
    let config = data.path().join("flow.json");
    let missing = data.path().join("no-such-producers.json");
    std::fs::write(
        &config,
        serde_json::json!({"evidence": {
            "signer": "owner/ci/.github/workflows/gate.yml", "fresh": null,
            "require": ["gate"], "negative": "negative", "producers": missing,
        }})
        .to_string(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["flow", "status", "Owner/Repo", "--data"])
        .arg(data.path())
        .arg("--config")
        .arg(&config)
        .env_clear()
        .env("GITHUB_API_URL", "http://127.0.0.1:1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap();
}

/// Unified local `cn flow status OWNER/REPO [PR]`: joins `flow.db` (`READONLY`)
/// with `ledger-index.db` (`READONLY`), works without `--config`, degrades
/// cleanly when ledger is unavailable, supports `--socket` fallback, renders
/// `--human`, reads the warm index without changing it, and makes no GitHub
/// call even with a token to make one.
#[test]
fn unified_local_status_joins_flow_db_and_ledger_index_and_socket_fallback() {
    use conary_core::index::LedgerIndex;
    use conary_core::op::{Actor, ActorKind, Body, Repo};
    use conary_core::policy::Class;
    use conary_core::{ChangeId, CommitId, RevisionId, Store, log::Lock};
    use conary_github::events::store::status::{
        self as unified, IndexUnavailable, LedgerSource, LedgerUnavailable, SocketUnavailable,
    };
    use conary_github::events::{Kick, Queue};
    use conary_github::flow::*;
    use ed25519_dalek::SigningKey;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let ledger_dir = tmp.path().join("ledger");
    let index_dir = tmp.path().join("index");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&ledger_dir).unwrap();

    let repo: Repo = "Owner/Repo".parse().unwrap();
    let now = jobs::now();

    // 1. Seed a real ledger + ledger-index.db with PR #3 raised to R2.
    {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let verifying = key.verifying_key();
        let mut store = Store::open(Lock::take(&ledger_dir).unwrap(), key, None).unwrap();
        let change_id = ChangeId::new().unwrap();
        let base: CommitId = "1".repeat(40).parse().unwrap();
        let head: CommitId = "a".repeat(40).parse().unwrap();
        let rev_id = RevisionId::new(&base, &head);
        store
            .record(Body::Observe {
                change: change_id,
                repo: repo.clone(),
                pr: 3,
                author: Actor {
                    kind: ActorKind::Person,
                    login: "owner".into(),
                    id: Some(1),
                    session: None,
                },
            })
            .unwrap();
        store
            .record(Body::Revision {
                change: change_id,
                base,
                head,
            })
            .unwrap();
        store
            .record(Body::Classify {
                change: change_id,
                revision: rev_id,
                class: Class::R2,
                because: Some("sensitive path".into()),
                docs: false,
                policy: "0".repeat(64),
                raised: vec![conary_core::policy::R2_LABEL.into()],
            })
            .unwrap();
        let head_anchor = store.head();
        conary_core::log::save_anchor(store.writer().unwrap().lock(), head_anchor, "a1").unwrap();
        drop(store);
        let _idx = LedgerIndex::open(&ledger_dir, &index_dir, verifying).unwrap();
    }

    // 2. Seed flow.db v2 with PR #3 record + active job + mailbox state.
    {
        let repo_dir = data.join("flow/owner/repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let rec = Record {
            sequence: 1,
            memory: Memory {
                wait: Some(Wait {
                    head: "a".repeat(40),
                    base: "1".repeat(40),
                    stage: Stage::Proof,
                    description: "Running proof".into(),
                    failure: None,
                    since: now - 30,
                    due: now + 600,
                }),
                retry: Some((Failure::Job, now + 120)),
                retry_why: Some("temporary failure".into()),
                ..Default::default()
            },
            decision: Some(Next {
                stage: Stage::Proof,
                step: Step::Wait {
                    until: Some(now + 120),
                },
                description: "Running proof".into(),
                wait_until: Some(now + 120),
                overdue_at: Some(now + 600),
                queued: None,
                proof: None,
                deadline: None,
                wait_on: Some(WaitOn::Steward),
                on_usage: false,
                owner_notice: None,
                switches: Vec::new(),
                priority: Level::High,
                degraded: vec![Degradation {
                    what: Degraded::Lookup {
                        check: "gate".into(),
                    },
                    why: "transient".into(),
                    since: Some(now - 10),
                }],
                recovery: None,
                owner: None,
            }),
            jobs: vec![jobs::Work {
                purpose: jobs::Purpose::Proof,
                job: Job {
                    id: "3-1".into(),
                    revision: Revision {
                        head: "a".repeat(40),
                        base: "1".repeat(40),
                        description: String::new(),
                    },
                    state: JobState::Running,
                    started: now - 20,
                    repeated: false,
                },
                path: repo_dir.join("3-1.job"),
                deadline: now + 300,
                posted: false,
                recipes: Default::default(),
                tree: None,
                slotless: false,
                sized: None,
                wait_cap: Some(now + 900),
                handed: Vec::new(),
                sent: Default::default(),
            }],
            ..Default::default()
        };
        let inv = serde_json::json!({
            "executable": "/bin/true",
            "task": {"kind": "describe"},
            "choice": null,
            "deadline": now + 300,
            "response_bytes": 65536
        });
        std::fs::write(repo_dir.join("3.json"), serde_json::to_vec(&rec).unwrap()).unwrap();
        std::fs::write(
            repo_dir.join("open"),
            format!(r#"{{"at":{now},"prs":[3]}}"#),
        )
        .unwrap();
        std::fs::write(repo_dir.join("3-1.job"), inv.to_string()).unwrap();
        let queue = Queue::open(&data).unwrap();
        queue
            .kick(Kick {
                repo: "Owner/Repo".into(),
                pr: None,
            })
            .unwrap();
    }

    // 3. The library call joins flow.db with the warm ledger-index.db: every
    //    call reads the ledger's facts from the index, answers the same, and
    //    leaves the index as it found it (read, never rebuilt or written).
    let opts = unified::Query {
        data: &data,
        repo: &repo,
        pr: Some(3),
        config: None,
        index_dir: &index_dir,
        socket: None,
        now,
    };
    let index_db = index_dir.join(conary_core::index::DB);
    let index_before = std::fs::read(&index_db).unwrap();
    let res = unified::inspect(&opts).unwrap();
    let answer = serde_json::to_value(&res).unwrap();
    for _ in 0..3 {
        let again = unified::inspect(&opts).unwrap();
        assert_eq!(again.ledger_source, LedgerSource::Index);
        assert_eq!(serde_json::to_value(&again).unwrap(), answer);
    }
    assert!(
        std::fs::read(&index_db).unwrap() == index_before,
        "reading status changed ledger-index.db"
    );
    assert_eq!(res.ledger_source, LedgerSource::Index);
    assert_eq!(res.details.len(), 1);
    let pr3 = &res.details[0];
    assert_eq!(pr3.pr, 3);
    assert_eq!(pr3.class, Some(Class::R2));
    assert_eq!(pr3.raises.len(), 1);
    assert_eq!(pr3.jobs.len(), 1);
    assert_eq!(pr3.jobs[0].job_id, "owner/repo#3-1");
    assert_eq!(pr3.degraded.len(), 1);
    assert!(pr3.retry.is_some());

    // 4. CLI invocation: works without --config, supports positional PR and
    //    --pr, --json and --human, and calls GitHub never: it has a token to
    //    call with, and the address it would call takes no connection.
    let github = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let github_url = format!("http://{}", github.local_addr().unwrap());
    for extra in [&["3"][..], &["--pr", "3"][..]] {
        let out = Command::new(env!("CARGO_BIN_EXE_cn"))
            .args(["flow", "status", "Owner/Repo"])
            .args(extra)
            .args(["--data"])
            .arg(&data)
            .args(["--index-dir"])
            .arg(&index_dir)
            .args(["--json"])
            .env_clear()
            .env("GITHUB_API_URL", &github_url)
            .env("GH_TOKEN", "a token")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{extra:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(parsed["ledger_source"], "index");
        assert_eq!(parsed.get("ledger_unavailable"), None, "{parsed}");
        assert_eq!(parsed["details"][0]["pr"], 3);
        assert_eq!(parsed["details"][0]["class"], "R2");
        assert_eq!(parsed["details"][0]["jobs"][0]["job_id"], "owner/repo#3-1");
    }

    let human = Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["--human", "flow", "status", "Owner/Repo", "3", "--data"])
        .arg(&data)
        .args(["--index-dir"])
        .arg(&index_dir)
        .env_clear()
        .env("GITHUB_API_URL", &github_url)
        .env("GH_TOKEN", "a token")
        .output()
        .unwrap();
    assert!(human.status.success());
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(text.contains("Owner/Repo"), "{text}");
    assert!(
        text.lines().next().unwrap().ends_with(", ledger: index)"),
        "{text}"
    );
    assert!(text.contains("#3"), "{text}");
    assert!(text.contains("R2"), "{text}");
    // Each `cn` has exited: a call it made would be waiting to be accepted.
    github.set_nonblocking(true).unwrap();
    let called = github.accept().map(|(_, from)| from);
    assert!(
        called
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock),
        "cn flow status called GitHub: {called:?}"
    );

    // 5. Graceful degradation when ledger-index.db and socket are both unavailable.
    let missing_idx = tmp.path().join("no-index");
    let degraded = unified::inspect(&unified::Query {
        data: &data,
        repo: &repo,
        pr: Some(3),
        config: None,
        index_dir: &missing_idx,
        socket: None,
        now,
    })
    .unwrap();
    assert_eq!(
        degraded.ledger_source,
        LedgerSource::Unavailable(LedgerUnavailable {
            index: IndexUnavailable::Absent,
            socket: SocketUnavailable::NotGiven,
        })
    );
    assert_eq!(degraded.details.len(), 1);
    assert_eq!(degraded.details[0].class, None);

    // 6. Socket fallback when ledger-index.db is unavailable, serving a real
    //    `conary_core::rpc::answer` (`change.get` returning a full `Change`
    //    with `current` + `classes` array + `raised`, NOT a mock `class` key).
    //    The server's store is open before its socket is bound, so the
    //    client that connects finds it ready to answer, not still opening.
    let sock_path = tmp.path().join("conaryd.sock");
    let key = SigningKey::from_bytes(&[7u8; 32]);
    let store = Store::open(Lock::take(&ledger_dir).unwrap(), key, None).unwrap();
    let listener = UnixListener::bind(&sock_path).unwrap();
    let server = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut line = String::new();
            let _ = BufReader::new(stream.try_clone().unwrap()).read_line(&mut line);
            if let Some(reply) = conary_core::rpc::answer(&line, |_| Ok(store.ledger())) {
                let _ = writeln!(stream, "{reply}");
            }
        }
    });
    let via_socket = unified::inspect(&unified::Query {
        data: &data,
        repo: &repo,
        pr: Some(3),
        config: None,
        index_dir: &missing_idx,
        // Time enough that only a hang runs it out: this server answers.
        socket: Some(unified::Socket {
            path: &sock_path,
            budget: std::time::Duration::from_secs(30),
        }),
        now,
    })
    .unwrap();
    server.join().unwrap();
    assert_eq!(via_socket.ledger_source, LedgerSource::Socket);
    let json = serde_json::to_value(&via_socket).unwrap();
    assert_eq!(json["ledger_source"], "socket");
    assert_eq!(json.get("ledger_unavailable"), None, "{json}");
    assert_eq!(via_socket.details[0].class, Some(Class::R2));
    assert_eq!(via_socket.details[0].raises, vec!["r2"]);
}

/// A `conaryd` that takes the connection and never answers (busy, or
/// stalled) costs status one ask's budget and degrades it to `Unavailable`,
/// timed out: asked on one connection, it isn't asked again for the next
/// PR, and status answers rather than hanging.
#[test]
fn unified_status_gives_up_on_a_socket_that_never_answers_after_one_ask() {
    use conary_github::events::store::status::{
        self as unified, IndexUnavailable, LedgerSource, LedgerUnavailable, SocketUnavailable,
    };
    use conary_github::flow::{Data, Record, jobs};
    use std::io::BufRead;
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let repo: conary_core::op::Repo = "Owner/Repo".parse().unwrap();
    {
        let store = Data::open(&data, &repo).unwrap();
        store.save(3, &Record::default()).unwrap();
        store.save(4, &Record::default()).unwrap();
    }
    // Nothing accepts while status asks: the connection waits in the
    // listener's backlog, its request unread, as behind a busy daemon.
    let sock_path = tmp.path().join("conaryd.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let (done, status) = std::sync::mpsc::channel();
    let (asked_data, asked_sock) = (data.clone(), sock_path.clone());
    std::thread::spawn(move || {
        let read = unified::inspect(&unified::Query {
            data: &asked_data,
            repo: &repo,
            pr: None,
            config: None,
            index_dir: &tmp.path().join("no-index"),
            socket: Some(unified::Socket {
                path: &asked_sock,
                budget: Duration::from_millis(200),
            }),
            now: jobs::now(),
        })
        .unwrap();
        done.send((read, tmp)).unwrap();
    });
    // A bound on a hang, many budgets long: never a measure of speed.
    let (read, _tmp) = status
        .recv_timeout(Duration::from_secs(30))
        .expect("status hung on a socket that never answers");
    assert_eq!(
        read.ledger_source,
        LedgerSource::Unavailable(LedgerUnavailable {
            index: IndexUnavailable::Absent,
            socket: SocketUnavailable::TimedOut,
        })
    );
    let prs: Vec<_> = read.details.iter().map(|d| (d.pr, d.class)).collect();
    assert_eq!(prs, [(3, None), (4, None)]);

    // One connection, carrying one request: PR 3's, and none for PR 4.
    listener.set_nonblocking(true).unwrap();
    let (stream, _) = listener.accept().unwrap();
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let asked: Vec<serde_json::Value> = std::io::BufReader::new(stream)
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0]["method"], "change.get");
    assert_eq!(asked[0]["params"]["pr"], 3);
    let again = listener.accept().map(|_| ());
    assert!(
        again
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock),
        "status asked again on a new connection: {again:?}"
    );
}
