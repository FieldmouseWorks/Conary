//! `conary-core`'s integration tests, one binary: Cargo links each test
//! target against the whole dependency graph, so every test here is a
//! module of this one rather than a target of its own.
//!
//! `tests/support/` stays beside this directory and is no module of it:
//! `nested_cargo.rs` is shared with `conary-flow`'s tests by its path, and
//! `scripted_plugin.rs` is a program `scripted` compiles with rustc.

mod lessons;
mod plugin_group;
mod plugin_sessions;
mod plugin_v4;
mod plugin_v5;
mod plugin_wait;
mod scripted;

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
