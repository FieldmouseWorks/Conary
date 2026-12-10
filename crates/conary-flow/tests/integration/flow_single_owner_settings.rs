//! Tests for `settings.renovate_lock_wait` and `settings.settled_context`
//! deserialization, JSON schema metadata, effective listing, and validation.
use conary_flow::flow::schema::{self, From};
use conary_flow::flow::{Config, RenovateLockWait, SETTLED};
use serde_json::json;

fn load(file: &str) -> Result<Config, String> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("flow.json");
    std::fs::write(&path, file).unwrap();
    Config::load(&path).map_err(|e| e.to_string())
}

#[test]
fn renovate_lock_wait_loads_full_and_partial_and_appears_in_schema() {
    let full = load(
        r#"{"settings": {"renovate_lock_wait": {
            "event_gap": 10,
            "pass": 1800,
            "asks": 2,
            "standing": 7200,
            "releases": 4,
            "release_gap": 300
        }}}"#,
    )
    .unwrap();
    assert_eq!(
        full.settings.renovate_lock_wait,
        RenovateLockWait {
            event_gap: 10,
            pass: 1800,
            asks: 2,
            standing: 7200,
            releases: 4,
            release_gap: 300,
        }
    );
    assert_eq!(full.settings.renovate_lock_wait.interval(600), 2410);
    assert_eq!(full.settings.renovate_lock_wait.drain(600), 5 * 2410 + 600);
    assert_eq!(
        full.settings.renovate_lock_wait.recovery(600),
        2 * (7200 + 2410) + (5 * 2410 + 600)
    );
    assert_eq!(
        full.settings.renovate_lock_wait.grace(600, false),
        full.settings.renovate_lock_wait.drain(600)
    );
    assert_eq!(
        full.settings.renovate_lock_wait.grace(600, true),
        full.settings.renovate_lock_wait.recovery(600)
    );

    let partial = load(r#"{"settings": {"renovate_lock_wait": {"pass": 900}}}"#).unwrap();
    assert_eq!(
        partial.settings.renovate_lock_wait,
        RenovateLockWait {
            pass: 900,
            ..RenovateLockWait::default()
        }
    );

    let flow_schema = schema::flow().unwrap();
    let props = flow_schema["$defs"]["RenovateLockWait"]["properties"]
        .as_object()
        .unwrap();
    assert_eq!(props.len(), 6);
    for (name, option) in props {
        assert!(option["description"].is_string(), "{name}");
        assert_eq!(option["x-spender"], json!(false), "{name}");
        assert_eq!(option["x-live"], json!(true), "{name}");
    }

    let listing =
        schema::effective::<Config>(br#"{"settings": {"renovate_lock_wait": {"pass": 900}}}"#)
            .unwrap();
    let get = |name: &str| {
        let o = listing
            .options
            .iter()
            .find(|o| o.name == name)
            .unwrap_or_else(|| panic!("{name} isn't listed"));
        (o.value.clone(), o.from)
    };
    assert_eq!(
        get("settings.renovate_lock_wait.pass"),
        (json!(900), From::File)
    );
    assert_eq!(
        get("settings.renovate_lock_wait.event_gap"),
        (json!(20), From::Default)
    );
    assert_eq!(
        get("settings.renovate_lock_wait.standing"),
        (json!(21600), From::Default)
    );

    for refused in [
        r#"{"settings": {"renovate_lock_wait": {"secret_field": 1}}}"#,
        r#"{"settings": {"renovate_lock_wait": [20, 3600, 3, 21600, 3, 600]}}"#,
    ] {
        let err = load(refused).unwrap_err();
        assert!(!err.contains("secret_field"), "{err}");
    }
}

#[test]
fn settled_context_loads_appears_in_schema_and_validates_without_quoting() {
    let custom = load(r#"{"settings": {"settled_context": "ci/custom-settled"}}"#).unwrap();
    assert_eq!(custom.settings.settled_context, "ci/custom-settled");
    assert_eq!(Config::default().settings.settled_context, SETTLED);

    let flow_schema = schema::flow().unwrap();
    let option = &flow_schema["$defs"]["Settings"]["properties"]["settled_context"];
    assert_eq!(option["default"], json!(SETTLED));
    assert_eq!(option["x-spender"], json!(false));
    assert_eq!(option["x-live"], json!(true));
    assert!(option["description"].is_string());

    let listing =
        schema::effective::<Config>(br#"{"settings": {"settled_context": "ci/custom-settled"}}"#)
            .unwrap();
    let entry = listing
        .options
        .iter()
        .find(|o| o.name == "settings.settled_context")
        .unwrap();
    assert_eq!(entry.value, json!("ci/custom-settled"));
    assert_eq!(entry.from, From::File);

    // Invalid settled_context values are refused without quoting secrets.
    for bad in [
        json!(""),
        json!("   "),
        json!(" secret"),
        json!("secret "),
        json!("secret\nline"),
        json!("conary/secret"),
        json!("CONARY/secret"),
    ] {
        let raw = json!({"settings": {"settled_context": bad}}).to_string();
        let err = load(&raw).unwrap_err();
        assert!(err.contains("settings.settled_context"), "{bad}: {err}");
        assert!(
            !err.to_lowercase().contains("secret"),
            "error must not quote configured values: {err}"
        );
        assert!(schema::effective::<Config>(raw.as_bytes()).is_err());
    }

    // Proof names collide with custom settled_context (case-insensitively), while
    // `review-settled` is freed for proof names when settled_context is overridden.
    let proof_collision = json!({
        "settings": {
            "settled_context": "Secret/Settled",
            "proofs": {"secret/settled": {"Build": "checks.tests"}}
        }
    })
    .to_string();
    let err = load(&proof_collision).unwrap_err();
    assert!(err.contains("settings.proofs"), "{err}");
    assert!(!err.to_lowercase().contains("secret"), "{err}");

    let deferred_collision = json!({
        "settings": {
            "settled_context": "Custom/Settled",
            "deferred": {"checks": {"custom/settled": {"workflow": "ci.yml"}}}
        }
    })
    .to_string();
    let cfg = load(&deferred_collision).unwrap();
    assert!(cfg.settings.deferred.validate(&cfg.settings, None).is_err());

    let freed_default = json!({
        "settings": {
            "settled_context": "custom/settled",
            "proofs": {"review-settled": {"Build": "checks.tests"}}
        }
    })
    .to_string();
    let cfg = load(&freed_default).unwrap();
    assert!(cfg.settings.deferred.validate(&cfg.settings, None).is_ok());

    let freed_deferred = json!({
        "settings": {
            "settled_context": "custom/settled",
            "deferred": {"checks": {"review-settled": {"workflow": "ci.yml"}}}
        }
    })
    .to_string();
    let cfg = load(&freed_deferred).unwrap();
    assert!(cfg.settings.deferred.validate(&cfg.settings, None).is_ok());
}
