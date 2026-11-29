//! What this repository's own CI runs, and on what (FieldmouseWorks/Conary#706),
//! read from its workflow files. A change to a trigger that stops something
//! gating a landing would fail nothing on its own: the train would go on
//! landing without it. So these say it.
use serde_yaml_ng::Value;
use std::path::Path;

/// The workflow `name` in `.github/workflows`, as YAML.
fn workflow(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.github/workflows")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_yaml_ng::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// The branches a push of which runs `wf`.
fn pushed(wf: &Value) -> Vec<String> {
    wf["on"]["push"]["branches"]
        .as_sequence()
        .map(|b| {
            b.iter()
                .filter_map(|b| b.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// What job `job`'s steps run, one line each.
fn runs(wf: &Value, job: &str) -> String {
    wf["jobs"][job]["steps"]
        .as_sequence()
        .unwrap_or_else(|| panic!("no job {job}"))
        .iter()
        .filter_map(|s| s["run"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn condition<'a>(wf: &'a Value, job: &str) -> &'a str {
    wf["jobs"][job]["if"].as_str().unwrap_or_default()
}

/// The plain-cargo build: its whole run on each train candidate and main,
/// so the standalone build gates every landing, and on a PR only its fast
/// part, formatting and clippy.
#[test]
fn plain_cargo_runs_whole_on_what_lands_and_fast_on_a_pr() {
    let wf = workflow("cargo.yml");
    let branches = pushed(&wf);
    for branch in ["main", "conary/train/**"] {
        assert!(
            branches.iter().any(|b| b == branch),
            "no push of {branch} runs it: {branches:?}"
        );
    }
    assert!(!wf["on"]["pull_request"].is_null(), "a PR runs none of it");

    // The whole of it, on a push alone.
    assert_eq!(condition(&wf, "cargo"), "github.event_name == 'push'");
    let whole = runs(&wf, "cargo");
    for step in [
        "cargo fmt --all -- --check",
        "cargo clippy --workspace --all-targets --locked -- -D warnings",
        "cargo test --workspace --locked",
        "cargo build --release --locked",
    ] {
        assert!(whole.contains(step), "the whole run lacks {step:?}");
    }

    // A PR's: formatting and clippy, and nothing that builds or tests more.
    let lint = condition(&wf, "lint");
    assert!(
        lint.starts_with("github.event_name == 'pull_request'"),
        "{lint}"
    );
    let fast = runs(&wf, "lint");
    assert!(fast.contains("cargo fmt --all -- --check"), "{fast}");
    assert!(
        fast.contains("cargo clippy --workspace --all-targets --locked -- -D warnings"),
        "{fast}"
    );
    assert!(
        !fast.contains("cargo test") && !fast.contains("cargo build"),
        "{fast}"
    );
}
