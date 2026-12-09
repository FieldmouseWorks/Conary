//! `conary-flow`'s integration tests, one binary: Cargo links each test
//! target against the whole dependency graph, so every test here is a
//! module of this one rather than a target of its own.

mod flow_adapter_settings;
mod flow_execution;
mod flow_key_files;
mod flow_plugin;
mod flow_priority_settings;
mod flow_proof_names;
mod flow_settings;
mod flow_single_owner_settings;
mod flow_slot_wait;
mod flow_stage_labels_settings;
mod hook_events;
mod ledger_layout;
mod outside_reader;
mod workflows;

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
