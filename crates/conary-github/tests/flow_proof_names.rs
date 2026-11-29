//! A proof can't be named after a context the flow keeps for its own word
//! (`review-settled`, a `conary/` name): the CI reader ignores a proof's
//! statuses, so that word would go unread.
use conary_github::flow::Config;
use serde_json::json;

fn load(file: &str) -> Result<Config, String> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("flow.json");
    std::fs::write(&path, file).unwrap();
    Config::load(&path).map_err(|e| e.to_string())
}

fn proof(name: &str) -> String {
    json!({"settings": {"proofs": {name: {"Build": "checks.tests"}}}}).to_string()
}

#[test]
fn a_proof_named_after_a_context_the_flow_keeps_is_refused() {
    for name in [
        "conary/train",
        "CONARY/TRAIN",
        "conary/judgment",
        "Conary/Major",
        "review-settled",
        "Review-Settled",
    ] {
        let err = load(&proof(name)).unwrap_err();
        assert!(err.contains("settings.proofs"), "{name}: {err}");
    }
    for name in ["proof", "machine", "train", "conary-proof", "settled"] {
        assert!(load(&proof(name)).is_ok(), "{name}");
    }
}
