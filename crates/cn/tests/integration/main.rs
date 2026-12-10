//! `cn`'s integration tests, one binary: Cargo links each test target
//! against the whole dependency graph, so every test here is a module of
//! this one rather than a target of its own.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

/// Write an executable script in a short-lived child so this multithreaded
/// test process never holds a writable fd on a file another thread's
/// `Command::spawn` could inherit across `fork()` (Linux `ETXTBSY`).
pub(crate) fn write_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 0755 \"$1\"", "--"])
        .arg(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "failed to create {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    path
}

/// No test target but this one: Cargo makes one of every `tests/*.rs` and
/// `tests/*/main.rs`, so a new test file there would link again what this
/// binary already has. A new test is a module above.
#[test]
fn this_is_the_crates_one_integration_test_binary() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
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

/// Every integration test here runs in one multithreaded process alongside
/// concurrent `Command::spawn` calls, so writing and chmodding an executable
/// script in-process exposes Linux runs to `ETXTBSY`. Executable scripts must
/// go through `crate::write_executable`.
#[test]
fn no_integration_test_writes_executable_scripts_in_process() {
    fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_rs(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/integration");
    let mut files = Vec::new();
    collect_rs(&root, &mut files);
    files.sort();

    let mut offenders = Vec::new();
    for path in files {
        if path == root.join("main.rs") {
            continue;
        }
        let src = std::fs::read_to_string(&path).unwrap();
        let rel = path.strip_prefix(&root).unwrap().display().to_string();
        if src.contains("#!") && (src.contains("set_permissions") || src.contains("OpenOptionsExt"))
        {
            offenders.push(format!("{rel}: chmods an executable script in-process"));
        }
        if src.contains("fn write_executable(") {
            offenders.push(format!(
                "{rel}: duplicates write_executable instead of using crate::write_executable"
            ));
        }
    }
    assert!(
        offenders.is_empty(),
        "use crate::write_executable for executable test scripts to avoid Linux ETXTBSY:\n{}",
        offenders.join("\n")
    );
}

/// Verify `write_executable` produces a runnable script and executes cleanly
/// while sibling threads concurrently spawn child processes.
#[test]
fn write_executable_runs_without_etxtbsy_under_concurrent_spawns() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Stop(Arc<AtomicBool>);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let stop = Stop(Arc::new(AtomicBool::new(false)));
    let spawners: Vec<_> = (0..4)
        .map(|_| {
            let flag = Arc::clone(&stop.0);
            std::thread::spawn(move || {
                while !flag.load(Ordering::Relaxed) {
                    let status = Command::new("/bin/sh").args(["-c", ":"]).status().unwrap();
                    assert!(status.success());
                }
            })
        })
        .collect();

    for i in 0..20 {
        let script = write_executable(
            dir.path(),
            &format!("run-{i}.sh"),
            &format!("#!/bin/sh\nprintf 'ok-{i}\\n'\n"),
        );
        let out = Command::new(&script).output().unwrap();
        assert!(
            out.status.success(),
            "script {i} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, format!("ok-{i}\n").as_bytes());
    }

    drop(stop);
    for t in spawners {
        t.join().unwrap();
    }
}
