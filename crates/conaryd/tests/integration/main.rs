//! `conaryd`'s integration tests, one binary: Cargo links each test target
//! against the whole dependency graph, so every test here is a module of
//! this one rather than a target of its own.
//!
//! Sharing a process, a test leans on nothing that's the process's own: it
//! signals only the conaryd it started, by its pid; one serving in process
//! stops by a `Stop` of its own; none installs a signal handler
//! (`signal::on_signals` is the binary's). Nor on an fd being gone once
//! it's dropped, since a process another test starts holds a copy of every
//! fd until it execs: a socket left behind is one that never listened, and
//! a port for a conaryd is one `support::free` holds, never one a listener
//! gave up.

mod events;
mod gate_reuse;
mod index_serve;
mod mcp;
mod serve;
mod stop;
mod support;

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
