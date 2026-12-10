//! conaryd's configuration acted on as it reaches GitHub through the REST
//! client: a live option changed between passes, and the gate-reuse
//! lookup refusing a file without quoting it. The schema and the readers
//! without a GitHub to reach are conary-flow's to test
//! (`conary-flow/tests/integration/flow_settings.rs`).
use conary_github::events::{Live, Queue, Receiver, Rest};
use conary_github::flow::schema;
use conary_github::reuse;
use ring::hmac;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

fn sign(body: &[u8]) -> String {
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, b"s"), body);
    let hex: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256={hex}")
}
fn events(dir: &Path, change: impl FnOnce(&mut Value)) {
    let mut config = json!({
        "listen": "127.0.0.1:8090",
        "secret_path": dir.join("secret"),
        "repos": ["o/s"],
        "data": dir.join("data"),
        "flow_config": dir.join("flow.json"),
        "policy": dir.join("policy.json"),
        "token_command": "env TOKEN_KEY=hush true",
        "anchor_repo": null,
        "worker": "/nonexistent",
        "api": "http://127.0.0.1:1",
    });
    change(&mut config);
    std::fs::write(dir.join("events.json"), config.to_string()).unwrap();
}

/// conaryd took its repositories once, as it started. Now a change to the
/// list, which the schema says is live, is acted on at the next delivery
/// and the next pass, as a change to the flow's own options is.
#[test]
fn a_live_option_changed_between_passes_is_acted_on() {
    let dir = tempfile::tempdir().unwrap();
    events(dir.path(), |_| {});
    let live = Arc::new(Live::open(&dir.path().join("events.json")).unwrap());
    let queue = Arc::new(Queue::open(&live.started().data).unwrap());
    let etags = conary_github::Cache::open_for(None, &live.started().data)
        .unwrap()
        .etags(conary_github::cache::Scope::Flow);
    let listed = Arc::clone(&live);
    let mut receiver = Receiver::open(
        b"s".to_vec(),
        Box::new(move || listed.repos()),
        &live.started().data,
    )
    .unwrap();
    let body = br#"{"repository":{"full_name":"o/r"},"pull_request":{"number":3}}"#;
    let deliver = |receiver: &mut Receiver, id: &str| {
        receiver.receive(Some(&sign(body)), id, "pull_request", body, 1, &queue)
    };
    assert_eq!(deliver(&mut receiver, "1"), 202);
    assert!(queue.take(1).unwrap().is_none(), "o/r isn't listed yet");
    events(dir.path(), |c| c["repos"] = json!(["o/s", "o/r"]));
    assert_eq!(deliver(&mut receiver, "2"), 202);
    let work = queue.take(1).unwrap().expect("the next delivery kicks o/r");
    assert_eq!(work.repo, "o/r");

    // Its pass reads the flow's options as they are now.
    let ledger = dir.path().join("ledger");
    conary_core::log::load_or_create_key(&conary_core::log::key_path(&ledger)).unwrap();
    let ledger = conary_core::Kept::new(&ledger);
    std::fs::write(dir.path().join("policy.json"), b"{}").unwrap();
    std::fs::write(
        dir.path().join("flow.json"),
        json!({"settings": {"train": true}}).to_string(),
    )
    .unwrap();
    let trained = live
        .work(&Rest, &ledger, &work, &queue, Some(&etags))
        .unwrap_err()
        .to_string();
    assert!(trained.contains("require anchor_repo"), "{trained}");
    std::fs::write(
        dir.path().join("flow.json"),
        json!({"settings": {"train": false}}).to_string(),
    )
    .unwrap();
    let untrained = live
        .work(&Rest, &ledger, &work, &queue, Some(&etags))
        .unwrap_err()
        .to_string();
    assert!(!untrained.contains("anchor_repo"), "{untrained}");

    // Taken off the list, its mailbox retires without a pass.
    events(dir.path(), |c| c["repos"] = json!(["o/s"]));
    assert!(
        live.work(&Rest, &ledger, &work, &queue, Some(&etags))
            .unwrap()
            .is_empty()
    );
}

/// The gate-reuse configuration's `signer` and `repos` name a workflow and
/// repositories, and a value that doesn't parse as one is refused by the one
/// loader, without the value: a token command's credential written there,
/// in an otherwise good file, reaches no error, and no listing prints it, as
/// conaryd starts, as it reads the file again, or as `cn flow settings`
/// lists it.
#[test]
fn a_gate_reuse_option_that_doesnt_parse_is_refused_without_its_value() {
    let secret = "env KEY=hunter2 conary-token";
    let good = json!({
        "listen": "127.0.0.1:8091",
        "repos": ["o/r"],
        "token_command": "conary-token",
        "signer": "o/ci/.github/workflows/gate.yml",
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gate-reuse.json");
    std::fs::write(&path, good.to_string()).unwrap();
    let live = schema::Live::<reuse::Settings>::open(&path).unwrap();
    let mut bads = Vec::new();
    for (name, value) in [
        ("signer", json!(secret)),
        ("signer", json!("o/ci/hunter2.yml")),
        ("repos", json!([secret])),
        ("repos", json!(["o/r", "hunter2"])),
    ] {
        let mut bad = good.clone();
        bad[name] = value;
        bads.push(bad);
    }
    for bad in bads {
        let bytes = bad.to_string().into_bytes();
        std::fs::write(&path, &bytes).unwrap();
        let errors = [
            schema::load::<reuse::Settings>(&bytes)
                .err()
                .map(|e| e.to_string()),
            schema::effective::<reuse::Settings>(&bytes)
                .err()
                .map(|e| e.to_string()),
            schema::Live::<reuse::Settings>::open(&path)
                .err()
                .map(|e| e.to_string()),
            live.read().err().map(|e| e.to_string()),
            reuse::Lookup::open(&path).err(),
        ];
        for error in errors {
            let error = error.unwrap_or_else(|| panic!("{bad}: refused"));
            assert!(!error.contains("hunter2"), "{bad}: {error}");
        }
    }
    std::fs::write(&path, good.to_string()).unwrap();
    assert!(live.read().is_ok());
}
