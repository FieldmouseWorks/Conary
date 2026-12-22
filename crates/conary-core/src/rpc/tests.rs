use super::*;
use crate::Store;
use crate::id::CommitId;
use crate::op::{Actor, ActorKind, Authority, Body, CheckKind, Outcome};

fn c(n: &str) -> CommitId {
    n.repeat(40 / n.len()).parse().unwrap()
}

/// A ledger holding two changes on o/r: 1, landed with evidence on two
/// revisions, from session s; and 2, open, by a person.
fn ledger() -> (Ledger, ChangeId, RevisionId) {
    ledger_then(|_, _| Vec::new())
}

/// [`ledger`]'s, then what `more` gives for changes 1 and 2.
fn ledger_then(
    more: impl FnOnce(ChangeId, ChangeId) -> Vec<Body>,
) -> (Ledger, ChangeId, RevisionId) {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(
        crate::log::Lock::take(dir.path()).unwrap(),
        ed25519_dalek::SigningKey::from_bytes(&[4; 32]),
        None,
    )
    .unwrap();
    let (one, two) = (ChangeId::new().unwrap(), ChangeId::new().unwrap());
    let (old, landed) = (
        RevisionId::new(&c("a"), &c("c")),
        RevisionId::new(&c("a"), &c("b")),
    );
    let observe = |change, pr, kind, session: Option<&str>| Body::Observe {
        change,
        repo: "o/r".parse().unwrap(),
        pr,
        author: Actor {
            kind,
            login: "someone".into(),
            id: None,
            session: session.map(Into::into),
        },
    };
    let evidence = |revision, check: &str| Body::Evidence {
        change: one,
        revision,
        kind: CheckKind::Ci,
        check: check.into(),
        result: Outcome::Pass,
        source: "https://github.com/o/r/runs/1".into(),
        attest: None,
    };
    for body in [
        observe(one, 1, ActorKind::Agent, Some("s")),
        Body::Revision {
            change: one,
            base: c("a"),
            head: c("c"),
        },
        evidence(old, "stale"),
        Body::Revision {
            change: one,
            base: c("a"),
            head: c("b"),
        },
        evidence(landed, "flake"),
        Body::Land {
            change: one,
            revision: landed,
            before: c("a"),
            after: c("d"),
            by: Authority::Status {
                login: "steward".into(),
                id: None,
            },
            landed_at: None,
        },
        observe(two, 2, ActorKind::Person, None),
    ]
    .into_iter()
    .chain(more(one, two))
    {
        store.record(body).unwrap();
    }
    (store.ledger().clone(), one, landed)
}

fn prs(v: &Value) -> Vec<u64> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|c| c["pr"].as_u64().unwrap())
        .collect()
}

#[test]
fn a_change_is_found_by_its_id_or_its_pr() {
    let (ledger, one, _) = ledger();
    let by_id = call(&ledger, "change.get", &json!({"change": one.to_string()})).unwrap();
    assert_eq!(by_id["pr"], 1);
    assert_eq!(by_id["url"], "https://github.com/o/r/pull/1");
    assert_eq!(by_id["status"], "landed");
    let by_pr = call(&ledger, "change.get", &json!({"repo": "o/r", "pr": 1})).unwrap();
    assert_eq!(by_pr, by_id);
    // One that isn't there is nothing, not an error.
    let missing = call(&ledger, "change.get", &json!({"repo": "o/r", "pr": 3})).unwrap();
    assert!(missing.is_null());
}

#[test]
fn bad_params_are_refused_as_bad_params() {
    let (ledger, one, _) = ledger();
    for (method, params) in [
        ("change.get", json!({})),
        ("change.get", json!({"change": one.to_string(), "pr": 1})),
        ("change.get", json!({"change": "not an id"})),
        ("change.list", json!({"status": "merged"})),
        ("change.list", json!({"author": "someone"})),
        ("evidence.query", json!(null)),
        ("landings", json!({})),
        ("landings", json!({"repo": "not a repo"})),
    ] {
        let e = call(&ledger, method, &params).unwrap_err();
        assert_eq!(e.code, Error::INVALID_PARAMS, "{method} {params}: {e:?}");
    }
    let e = call(&ledger, "change.delete", &json!({})).unwrap_err();
    assert_eq!(e.code, Error::NO_METHOD);
}

#[test]
fn landings_are_the_notes_of_a_repos_landed_changes() {
    let (ledger, one, landed) = ledger();
    let got = call(&ledger, "landings", &json!({"repo": "O/R"})).unwrap();
    let notes: Vec<crate::notes::Note> = serde_json::from_value(got).unwrap();
    // The open change has no landing, so no note.
    assert_eq!(notes.len(), 1);
    assert_eq!((notes[0].change, notes[0].landing.revision), (one, landed));
    let elsewhere = call(&ledger, "landings", &json!({"repo": "o/other"})).unwrap();
    assert_eq!(elsewhere, json!([]));
}

#[test]
fn nothing_is_served_that_runs_git() {
    let (ledger, _, _) = ledger();
    let params = json!({"dir": "/", "path": "f", "line": 1});
    let e = call(&ledger, "why", &params).unwrap_err();
    assert_eq!(e.code, Error::NO_METHOD);
    assert!(METHODS.iter().all(|m| m.name != "why"));
}

#[test]
fn the_list_narrows_by_each_filter() {
    let (ledger, _, _) = ledger();
    let list = |p| prs(&call(&ledger, "change.list", &p).unwrap());
    assert_eq!(list(json!(null)), [1, 2]);
    assert_eq!(list(json!({"status": "open"})), [2]);
    assert_eq!(list(json!({"session": "s"})), [1]);
    assert_eq!(list(json!({"repo": "o/other"})), Vec::<u64>::new());
    assert_eq!(list(json!({"since": i64::MAX})), Vec::<u64>::new());
    assert_eq!(list(json!({"repo": "o/r", "since": 0})), [1, 2]);
}

#[test]
fn evidence_is_every_revisions_or_one() {
    let (ledger, one, landed) = ledger();
    let checks = |p| -> Vec<String> {
        call(&ledger, "evidence.query", &p)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["check"].as_str().unwrap().to_owned())
            .collect()
    };
    let id = one.to_string();
    assert_eq!(checks(json!({"change": id})), ["stale", "flake"]);
    let only = json!({"change": id, "revision": landed.to_string()});
    assert_eq!(checks(only), ["flake"]);
}

#[test]
fn every_method_listed_is_one_that_answers() {
    let (ledger, _, _) = ledger();
    for m in METHODS {
        assert_eq!((m.params)()["type"], "object", "{}", m.name);
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": m.name, "params": {"nothing": 1}});
        let r = reply(&line.to_string(), &ledger);
        assert_eq!(r["error"]["code"], Error::INVALID_PARAMS, "{}: {r}", m.name);
    }
}

#[test]
fn at_answers_another_call_from_the_ledger_as_it_stood_then() {
    let (now, _, _) = ledger();
    let then = Ledger::replay(&[] as &[crate::op::Op]).unwrap();
    let asked = std::cell::Cell::new(None);
    let at = |line: &str| -> Value {
        let r = answer(line, |t| {
            asked.set(Some(t));
            Ok(if t.is_some() { &then } else { &now })
        });
        serde_json::from_str(&r.unwrap()).unwrap()
    };
    let r = at(
        r#"{"jsonrpc":"2.0","id":1,"method":"at","params":{"time":1700,"method":"change.list"}}"#,
    );
    assert_eq!((&r["result"], asked.get()), (&json!([]), Some(Some(1700))));
    let r = at(
        r#"{"jsonrpc":"2.0","id":1,"method":"at","params":{"time":5,"method":"change.get","params":{"repo":"o/r","pr":1}}}"#,
    );
    assert_eq!((&r["result"], asked.get()), (&Value::Null, Some(Some(5))));
    // Without at, it's the ledger now.
    let r = at(r#"{"jsonrpc":"2.0","id":1,"method":"change.get","params":{"repo":"o/r","pr":1}}"#);
    assert_eq!((&r["result"]["pr"], asked.get()), (&json!(1), Some(None)));
    // The call it names gets its params, and says what's wrong with them.
    let r = at(
        r#"{"jsonrpc":"2.0","id":1,"method":"at","params":{"time":5,"method":"change.get","params":{"pr":"x"}}}"#,
    );
    assert_eq!(r["error"]["code"], Error::INVALID_PARAMS, "{r}");
}

#[test]
fn at_names_one_of_the_other_calls_and_a_time_before_the_ledger_is_read() {
    for params in [
        json!({"time": 1, "method": "at", "params": {"time": 1, "method": "change.list"}}),
        json!({"time": 1, "method": "nope"}),
        json!({"method": "change.list"}),
        json!({"time": "yesterday", "method": "change.list"}),
        json!({"time": 1, "method": "change.list", "extra": 1}),
    ] {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "at", "params": params}).to_string();
        let r = answer::<&Ledger>(&line, |_| panic!("read the ledger for {line}")).unwrap();
        let r: Value = serde_json::from_str(&r).unwrap();
        assert_eq!(r["error"]["code"], Error::INVALID_PARAMS, "{line}: {r}");
    }
    // What it says it names is every other call.
    let at = METHODS.iter().find(|m| m.name == "at").unwrap();
    let named = (at.params)()["properties"]["method"]["enum"].clone();
    let others: Vec<_> = METHODS
        .iter()
        .map(|m| m.name)
        .filter(|m| *m != "at")
        .collect();
    assert_eq!(named, json!(others));
}

fn reply(line: &str, ledger: &Ledger) -> Value {
    serde_json::from_str(&answer(line, |_| Ok(ledger)).unwrap()).unwrap()
}

#[test]
fn a_line_gets_a_response_with_its_id() {
    let (ledger, _, _) = ledger();
    let r = reply(
        r#"{"jsonrpc":"2.0","id":"x","method":"change.get","params":{"repo":"o/r","pr":2}}"#,
        &ledger,
    );
    assert_eq!((&r["id"], &r["result"]["pr"]), (&json!("x"), &json!(2)));
    let r = reply(r#"{"jsonrpc":"2.0","id":4,"method":"nope"}"#, &ledger);
    assert_eq!(
        (&r["id"], &r["error"]["code"]),
        (&json!(4), &json!(Error::NO_METHOD))
    );
}

#[test]
fn a_null_id_is_a_request_and_gets_its_response() {
    let (ledger, _, _) = ledger();
    let r = reply(
        r#"{"jsonrpc":"2.0","id":null,"method":"change.list"}"#,
        &ledger,
    );
    assert!(r.as_object().unwrap().contains_key("id"), "{r}");
    assert_eq!((&r["id"], &r["result"][0]["pr"]), (&Value::Null, &json!(1)));
}

#[test]
fn a_malformed_line_is_answered_without_reading_the_ledger() {
    for (line, code) in [
        ("{not json", Error::PARSE),
        (r#"{"jsonrpc":"2.0","id":1}"#, Error::INVALID_REQUEST),
        (
            r#"{"jsonrpc":"1.0","id":1,"method":"why"}"#,
            Error::INVALID_REQUEST,
        ),
        (r#"[1]"#, Error::INVALID_REQUEST),
        (
            r#"{"jsonrpc":"2.0","id":true,"method":"change.list"}"#,
            Error::INVALID_REQUEST,
        ),
        (
            r#"{"jsonrpc":"2.0","id":[1],"method":"change.list"}"#,
            Error::INVALID_REQUEST,
        ),
        (
            r#"{"jsonrpc":"2.0","id":{},"method":"change.list"}"#,
            Error::INVALID_REQUEST,
        ),
    ] {
        let r = answer::<&Ledger>(line, |_| panic!("read the ledger for {line}")).unwrap();
        let r: Value = serde_json::from_str(&r).unwrap();
        assert_eq!(r["error"]["code"], code, "{line}");
    }
}

#[test]
fn a_ledger_that_cant_be_read_fails_the_call() {
    let r = answer::<&Ledger>(r#"{"jsonrpc":"2.0","id":1,"method":"change.list"}"#, |_| {
        Err("the log doesn't verify".into())
    })
    .unwrap();
    let r: Value = serde_json::from_str(&r).unwrap();
    assert_eq!(r["error"]["code"], Error::FAILED);
    assert_eq!(r["error"]["message"], "the log doesn't verify");
}

#[test]
fn a_notification_gets_no_response() {
    let (ledger, _, _) = ledger();
    let line = r#"{"jsonrpc":"2.0","method":"change.list"}"#;
    assert!(answer(line, |_| Ok(&ledger)).is_none());
    // Not even when it fails.
    assert!(answer(r#"{"jsonrpc":"2.0","method":"nope"}"#, |_| Ok(&ledger)).is_none());
}

#[test]
fn an_undo_and_what_it_reverts_name_each_other() {
    // Change 2 is the undo of 1, and has landed.
    let (ledger, one, _) = ledger_then(|one, two| {
        vec![
            Body::Revision {
                change: two,
                base: c("d"),
                head: c("e"),
            },
            Body::Undo {
                reason: Some("The landed change broke the health check".into()),
                change: two,
                reverts: vec![one],
                asked: crate::op::Asked::Change,
            },
            Body::Land {
                change: two,
                revision: RevisionId::new(&c("d"), &c("e")),
                before: c("d"),
                after: c("f"),
                by: Authority::Status {
                    login: "steward".into(),
                    id: None,
                },
                landed_at: None,
            },
        ]
    });
    let two = ledger.by_pr(&"o/r".parse().unwrap(), 2).unwrap().id;
    let list = call(&ledger, "change.list", &json!(null)).unwrap();
    assert_eq!(list[0]["status"], "reverted");
    assert_eq!(list[0]["reverted_by"], two.to_string());
    assert_eq!(list[1]["reverts"], json!([one.to_string()]));
    let undo = call(&ledger, "change.get", &json!({"change": two.to_string()})).unwrap();
    assert_eq!(
        undo["undo"]["reason"],
        "The landed change broke the health check"
    );
    let reverted = call(&ledger, "change.list", &json!({"status": "reverted"})).unwrap();
    assert_eq!(prs(&reverted), [1]);
}

#[test]
fn the_list_offers_every_status_it_filters_by() {
    let list = METHODS.iter().find(|m| m.name == "change.list").unwrap();
    let offered = &(list.params)()["properties"]["status"]["enum"];
    let every: Vec<Value> = Status::ALL.iter().map(|s| json!(s)).collect();
    assert_eq!(offered, &json!(every));
    assert!(every.contains(&json!("reverted")));
    let ledger = Ledger::default();
    for status in every {
        call(&ledger, "change.list", &json!({"status": status})).unwrap();
    }
}

#[test]
fn search_queries_intents_and_validates_params() {
    let (ledger, _, _) = ledger_then(|one, two| {
        vec![
            Body::Intent {
                change: one,
                summary: "storage: stream WAL checkpoints".into(),
                body: "fixes \"quoted phrases\" in BufReader".into(),
                task: Some("O/R#42".into()),
            },
            Body::Intent {
                change: two,
                summary: "storage: open follow-up".into(),
                body: "tracks streaming follow-up".into(),
                task: None,
            },
        ]
    });
    let search = |p| prs(&call(&ledger, "search", &p).unwrap());
    assert_eq!(search(json!({"query": "BufReader"})), [1]);
    assert_eq!(search(json!({"query": "\"quoted phrases\""})), [1]);
    assert_eq!(search(json!({"query": "o/r#42"})), [1]);
    assert_eq!(search(json!({"query": "stream*"})), [2, 1]);
    assert_eq!(search(json!({"query": "storage", "status": "landed"})), [1]);
    assert_eq!(
        search(json!({"query": "storage", "repo": "O/R", "limit": 1})),
        [2]
    );
    assert_eq!(
        search(json!({"query": "storage", "repo": "o/other"})),
        Vec::<u64>::new()
    );
    assert_eq!(search(json!({"query": "   ---   "})), Vec::<u64>::new());

    for bad in [
        json!({}),
        json!({"query": "storage", "limit": 0}),
        json!({"query": "storage", "limit": MAX_SEARCH_LIMIT + 1}),
        json!({"query": "storage", "repo": "not-a-repo"}),
        json!({"query": "storage", "status": "merged"}),
    ] {
        let e = call(&ledger, "search", &bad).unwrap_err();
        assert_eq!(e.code, Error::INVALID_PARAMS, "{bad}: {e:?}");
    }
}
