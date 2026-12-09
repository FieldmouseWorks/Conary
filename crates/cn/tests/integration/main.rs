//! `cn`'s integration tests, one binary: Cargo links each test target
//! against the whole dependency graph, so every test here is a module of
//! this one rather than a target of its own.

mod attest;
mod attest_ci;
mod cache;
mod flow_db;
mod flow_pause;
mod flow_settings;
mod flow_status;
mod flow_store;
mod flow_worker_reap;
mod gate_reuse;
mod hub;
mod index;
mod ledger;
mod plugin;
mod reference_cmd_continue;
mod reference_plugins;
mod sync;

/// No test target but this one: Cargo makes one of every `tests/*.rs` and
/// `tests/*/main.rs`, so a new test file there would link again what this
/// binary already has. A new test is a module above.
#[test]
fn this_is_the_crates_one_integration_test_binary() {
    let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut targets: Vec<String> = std::fs::read_dir(&tests)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            (path.is_file() && path.extension().is_some_and(|e| e == "rs"))
                || path.join("main.rs").is_file()
        })
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    targets.sort();
    assert_eq!(targets, ["integration"], "in {}", tests.display());
}
