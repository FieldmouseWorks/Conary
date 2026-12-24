//! Target-qualified runtime verification for `cn attest judge-negative`.
//!
//! Validates compile-config signatures (`CFG|...`) and isolated per-process
//! test/doctest records (`CARGO_TARGET_<TRIPLE>_RUNNER` and `RUSTDOC` wrappers)
//! across `base_tree`, `negative`, and `head_tree`.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::Result;
use conary_github::attest::ci::cargo_inspect::{
    self, CargoVerification, RecordedBinary, RecordedRun, TargetExpectation, TargetKey,
};

/// Result of executing `--build` + `--run` on a single materialized tree.
pub(super) struct TreeExecution {
    pub passed: bool,
    pub compile_configs: BTreeSet<String>,
    pub runs: Vec<RecordedRun>,
}

/// Target-qualified passing test identities observed on `head_tree`, used to
/// prove that at least one test that failed on `negative` executed and passed
/// with the exact same target identity on `head`.
#[derive(Default)]
pub(super) struct HeadPassRecord {
    pub passed_libtests: BTreeSet<(TargetKey, String)>,
    pub passed_harness_false: BTreeSet<TargetKey>,
    pub passed_doctests: BTreeSet<(String, String)>,
}

/// Parsed results from a single isolated libtest or `rustdoc --test` process.
#[derive(Clone, Debug, Default)]
pub(super) struct SingleLibtestOutput {
    pub passed: BTreeMap<String, usize>,
    pub failed: BTreeMap<String, usize>,
    pub ignored: usize,
    pub summary_ok: bool,
    pub summary_passed: usize,
    pub summary_failed: usize,
    pub summary_saw_any: bool,
    pub reconciliation_error: Option<String>,
}

pub(super) fn verify_compile_configs(
    label: &str,
    observed: &BTreeSet<String>,
    expected: &BTreeSet<String>,
) -> Result<()> {
    if expected.is_empty() {
        return Ok(());
    }
    if observed.is_empty() {
        return Err(format!(
            "`--build`/`--run` on {label} recorded no workspace rustc compilations (was `RUSTC_WORKSPACE_WRAPPER` cleared or compilation skipped?); cannot verify Cargo configuration matches inspection"
        )
        .into());
    }
    let mismatches: Vec<&str> = observed
        .iter()
        .filter(|cfg| !expected.contains(*cfg))
        .take(5)
        .map(String::as_str)
        .collect();
    if !mismatches.is_empty() {
        return Err(format!(
            "`--build`/`--run` on {label} compiled with different Cargo/rustc configuration than `cargo_inspect` ([{}]); pass matching `--cargo-arg` flags (e.g. `--cargo-arg=--all-features`)",
            mismatches.join(", ")
        )
        .into());
    }
    Ok(())
}

/// Verify that every active libtest target, custom `harness = false` target,
/// and active doctest crate executed and passed cleanly on `label` (`base` or
/// `head`).
pub(super) fn verify_tree_pass_run(
    label: &str,
    targets: &BTreeMap<TargetKey, TargetExpectation>,
    active_doctests: &BTreeMap<String, BTreeMap<String, usize>>,
    expected_configs: &BTreeSet<String>,
    exec: &TreeExecution,
    bin_map: &BTreeMap<String, RecordedBinary>,
) -> Result<HeadPassRecord> {
    verify_compile_configs(label, &exec.compile_configs, expected_configs)?;

    let mut pass_record = HeadPassRecord::default();
    let mut covered_targets: BTreeSet<TargetKey> = BTreeSet::new();
    let mut covered_doc_crates: BTreeSet<String> = BTreeSet::new();

    for rec in &exec.runs {
        match rec {
            RecordedRun::Test {
                exe,
                exit_code,
                stdout,
                stderr,
                ..
            } => {
                let (key, exp) = resolve_test_target(label, exe, targets, bin_map)?;
                let clean_out = strip_ansi(stdout.as_bytes());
                let clean_err = strip_ansi(stderr.as_bytes());
                if *exit_code != 0 {
                    return Err(format!(
                        "test target `{}` ({}) exited with code {exit_code} on {label}",
                        key.name, exp.src_rel
                    )
                    .into());
                }
                if exp.is_harness_false {
                    covered_targets.insert(key.clone());
                    pass_record.passed_harness_false.insert(key);
                } else {
                    if output_has_compile_or_runner_failure(&clean_out)
                        || output_has_compile_or_runner_failure(&clean_err)
                    {
                        return Err(format!(
                            "test target `{}` ({}) reported a compile or runner error on {label}",
                            key.name, exp.src_rel
                        )
                        .into());
                    }
                    let parsed = parse_single_libtest_stdout(&clean_out);
                    validate_libtest_process(label, &key.name, &exp.src_rel, *exit_code, &parsed)?;
                    if !parsed.failed.is_empty() || !parsed.summary_ok {
                        return Err(format!(
                            "test target `{}` ({}) reported failing tests on {label}",
                            key.name, exp.src_rel
                        )
                        .into());
                    }
                    let expected_map: BTreeMap<String, usize> = exp
                        .active_tests
                        .iter()
                        .map(|n| (n.clone(), 1usize))
                        .collect();
                    if parsed.passed != expected_map {
                        return Err(format!(
                            "test target `{}` ({}) on {label} passed {:?} instead of expected active tests {:?}",
                            key.name,
                            exp.src_rel,
                            parsed.passed.keys().collect::<Vec<_>>(),
                            expected_map.keys().collect::<Vec<_>>()
                        )
                        .into());
                    }
                    covered_targets.insert(key.clone());
                    for name in &exp.active_tests {
                        pass_record
                            .passed_libtests
                            .insert((key.clone(), name.clone()));
                    }
                }
            }
            RecordedRun::Doc {
                crate_name,
                exit_code,
                stdout,
                stderr,
                ..
            } => {
                let clean_out = strip_ansi(stdout.as_bytes());
                let clean_err = strip_ansi(stderr.as_bytes());
                if *exit_code != 0
                    || output_has_compile_or_runner_failure(&clean_out)
                    || output_has_compile_or_runner_failure(&clean_err)
                {
                    return Err(format!(
                        "doctests for crate `{crate_name}` failed or errored on {label} (exit {exit_code})"
                    )
                    .into());
                }
                let parsed = parse_single_libtest_stdout(&clean_out);
                validate_libtest_process(label, crate_name, "doctests", *exit_code, &parsed)?;
                let empty = BTreeMap::new();
                let expected_docs = active_doctests.get(crate_name).unwrap_or(&empty);
                if parsed.passed != *expected_docs || !parsed.failed.is_empty() {
                    return Err(format!(
                        "doctests for crate `{crate_name}` on {label} passed {:?} instead of expected {:?}",
                        parsed.passed, expected_docs
                    )
                    .into());
                }
                covered_doc_crates.insert(crate_name.clone());
                for doc_key in expected_docs.keys() {
                    pass_record
                        .passed_doctests
                        .insert((crate_name.clone(), doc_key.clone()));
                }
            }
        }
    }

    for (key, exp) in targets {
        let required = exp.is_harness_false || !exp.active_tests.is_empty();
        if required && !covered_targets.contains(key) {
            return Err(format!(
                "required test target `{}` ({}) did not execute on {label}; refusing incomplete or filtered test execution",
                key.name, exp.src_rel
            )
            .into());
        }
    }
    for (crate_name, docs) in active_doctests {
        if !docs.is_empty() && !covered_doc_crates.contains(crate_name) {
            return Err(format!(
                "required doctests for crate `{crate_name}` did not execute on {label}; refusing incomplete test execution"
            )
            .into());
        }
    }

    Ok(pass_record)
}

/// Verify exact per-target coverage and target-qualified failure attribution on
/// the signed `negative_tree`.
pub(super) fn verify_negative_run(
    v: &CargoVerification,
    neg_exec: &TreeExecution,
    head_pass: &HeadPassRecord,
    bin_map: &BTreeMap<String, RecordedBinary>,
) -> Result<()> {
    verify_compile_configs(
        "negative",
        &neg_exec.compile_configs,
        &v.neg_compile_configs,
    )?;

    let mut covered_targets: BTreeSet<TargetKey> = BTreeSet::new();
    let mut covered_doc_crates: BTreeSet<String> = BTreeSet::new();
    let mut failed_libtests: BTreeSet<(TargetKey, String)> = BTreeSet::new();
    let mut failed_harness_false: BTreeSet<TargetKey> = BTreeSet::new();
    let mut failed_doctests: BTreeSet<(String, String)> = BTreeSet::new();

    for rec in &neg_exec.runs {
        match rec {
            RecordedRun::Test {
                exe,
                exit_code,
                stdout,
                stderr,
                ..
            } => {
                let (key, exp) = resolve_test_target("negative", exe, &v.neg_targets, bin_map)?;
                let clean_out = strip_ansi(stdout.as_bytes());
                let clean_err = strip_ansi(stderr.as_bytes());
                if exp.is_harness_false {
                    if output_has_compile_or_runner_failure(&clean_out)
                        || output_has_compile_or_runner_failure(&clean_err)
                    {
                        return Err(format!(
                            "custom-harness target `{}` ({}) failed to launch on negative",
                            key.name, exp.src_rel
                        )
                        .into());
                    }
                    covered_targets.insert(key.clone());
                    if *exit_code != 0 {
                        failed_harness_false.insert(key);
                    }
                } else {
                    if output_has_compile_or_runner_failure(&clean_out)
                        || output_has_compile_or_runner_failure(&clean_err)
                    {
                        return Err(format!(
                            "test target `{}` ({}) reported a compile or runner error on negative",
                            key.name, exp.src_rel
                        )
                        .into());
                    }
                    let parsed = parse_single_libtest_stdout(&clean_out);
                    validate_libtest_process(
                        "negative",
                        &key.name,
                        &exp.src_rel,
                        *exit_code,
                        &parsed,
                    )?;
                    let mut executed: BTreeMap<String, usize> = BTreeMap::new();
                    for (name, &c) in &parsed.passed {
                        *executed.entry(name.clone()).or_insert(0) += c;
                    }
                    for (name, &c) in &parsed.failed {
                        *executed.entry(name.clone()).or_insert(0) += c;
                        failed_libtests.insert((key.clone(), name.clone()));
                    }
                    let expected_map: BTreeMap<String, usize> = exp
                        .active_tests
                        .iter()
                        .map(|n| (n.clone(), 1usize))
                        .collect();
                    if executed != expected_map {
                        return Err(format!(
                            "test target `{}` ({}) on negative executed {:?} instead of expected active tests {:?}",
                            key.name,
                            exp.src_rel,
                            executed.keys().collect::<Vec<_>>(),
                            expected_map.keys().collect::<Vec<_>>()
                        )
                        .into());
                    }
                    covered_targets.insert(key);
                }
            }
            RecordedRun::Doc {
                crate_name,
                exit_code,
                stdout,
                stderr,
                ..
            } => {
                let clean_out = strip_ansi(stdout.as_bytes());
                let clean_err = strip_ansi(stderr.as_bytes());
                if output_has_compile_or_runner_failure(&clean_out)
                    || output_has_compile_or_runner_failure(&clean_err)
                {
                    return Err(format!(
                        "doctests for crate `{crate_name}` reported a compile or runner error on negative"
                    )
                    .into());
                }
                let parsed = parse_single_libtest_stdout(&clean_out);
                validate_libtest_process("negative", crate_name, "doctests", *exit_code, &parsed)?;
                let mut executed: BTreeMap<String, usize> = BTreeMap::new();
                for (name, &c) in &parsed.passed {
                    *executed.entry(name.clone()).or_insert(0) += c;
                }
                for (name, &c) in &parsed.failed {
                    *executed.entry(name.clone()).or_insert(0) += c;
                    failed_doctests.insert((crate_name.clone(), name.clone()));
                }
                let empty = BTreeMap::new();
                let expected_docs = v.neg_active_doctests.get(crate_name).unwrap_or(&empty);
                if executed != *expected_docs {
                    return Err(format!(
                        "doctests for crate `{crate_name}` on negative executed {:?} instead of expected {:?}",
                        executed, expected_docs
                    )
                    .into());
                }
                covered_doc_crates.insert(crate_name.clone());
            }
        }
    }

    // 1. Every active target and doctest crate on the signed `negative_tree`
    //    must have executed (catches fail-fast, skipped binaries, duplicate runs
    //    of one binary masking another, and forged stdout).
    for (key, exp) in &v.neg_targets {
        let required = exp.is_harness_false || !exp.active_tests.is_empty();
        if required && !covered_targets.contains(key) {
            return Err(format!(
                "active test target `{}` ({}) on the signed negative tree did not execute; run `cargo test` with `--no-fail-fast` so every test target executes",
                key.name, exp.src_rel
            )
            .into());
        }
    }
    for (crate_name, docs) in &v.neg_active_doctests {
        if !docs.is_empty() && !covered_doc_crates.contains(crate_name) {
            return Err(format!(
                "active doctests for crate `{crate_name}` on the signed negative tree did not execute"
            )
            .into());
        }
    }

    // 2. Target-qualified failure attribution: at least one test, custom
    //    harness, or doctest that failed on `negative` MUST have executed and
    //    passed on `head` with the exact same target identity.
    let libtest_caught = failed_libtests
        .iter()
        .any(|k| head_pass.passed_libtests.contains(k));
    let harness_caught = failed_harness_false
        .iter()
        .any(|k| head_pass.passed_harness_false.contains(k));
    let doctest_caught = failed_doctests
        .iter()
        .any(|k| head_pass.passed_doctests.contains(k));

    if !libtest_caught && !harness_caught && !doctest_caught {
        if failed_libtests.is_empty()
            && failed_harness_false.is_empty()
            && failed_doctests.is_empty()
        {
            return Err(
                "negative execution reported no failing test target, libtest case, or doctest; cannot verify which test caught base".into(),
            );
        }
        return Err(
            "no failing negative test target/case executed and passed with the same target identity on head; a regression test must pass on head and fail on base".into(),
        );
    }

    Ok(())
}

fn resolve_test_target<'a>(
    label: &str,
    exe: &str,
    targets: &'a BTreeMap<TargetKey, TargetExpectation>,
    bin_map: &BTreeMap<String, RecordedBinary>,
) -> Result<(TargetKey, &'a TargetExpectation)> {
    let fname = Path::new(exe)
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("unparseable test executable path `{exe}` on {label}"))?;
    let stem = fname.strip_suffix(".exe").unwrap_or(fname);
    let bin = bin_map.get(stem).ok_or_else(|| {
        format!(
            "executed test binary `{fname}` on {label} was not recorded by `RUSTC_WORKSPACE_WRAPPER`; refusing unverified or pre-built test executable"
        )
    })?;

    let norm_src = cargo_inspect::normalize_slash_path(&bin.src_file);
    let norm_manifest = cargo_inspect::normalize_slash_path(&bin.manifest_dir);
    let matches: Vec<(&TargetKey, &TargetExpectation)> = targets
        .iter()
        .filter(|(k, exp)| {
            if exp.crate_name != bin.crate_name || exp.is_harness_false == bin.is_test {
                return false;
            }
            if !norm_src.is_empty() {
                let src_ok = norm_src == exp.ws_src_rel
                    || norm_src == exp.src_rel
                    || norm_src.ends_with(&format!("/{}", exp.ws_src_rel));
                if !src_ok {
                    return false;
                }
            }
            if !norm_manifest.is_empty()
                && let Some(parent) = Path::new(&k.manifest_rel).parent().and_then(|p| p.to_str())
                && !parent.is_empty()
            {
                let dir_ok =
                    norm_manifest == parent || norm_manifest.ends_with(&format!("/{parent}"));
                if !dir_ok {
                    return false;
                }
            }
            true
        })
        .collect();

    match matches.as_slice() {
        [(k, exp)] => Ok(((*k).clone(), *exp)),
        [] => Err(format!(
            "executed test binary `{fname}` (crate `{}`, src `{}`) on {label} does not match any expected Cargo target",
            bin.crate_name, bin.src_file
        )
        .into()),
        _ => Err(format!(
            "executed test binary `{fname}` (crate `{}`, src `{}`) on {label} matched multiple Cargo targets ambiguously",
            bin.crate_name, bin.src_file
        )
        .into()),
    }
}

fn validate_libtest_process(
    label: &str,
    target_name: &str,
    src_rel: &str,
    exit_code: i32,
    parsed: &SingleLibtestOutput,
) -> Result<()> {
    if let Some(err) = &parsed.reconciliation_error {
        return Err(format!(
            "libtest output for `{target_name}` ({src_rel}) on {label} failed reconciliation: {err}"
        )
        .into());
    }
    if !parsed.summary_saw_any {
        return Err(format!(
            "libtest target `{target_name}` ({src_rel}) on {label} emitted no `test result:` summary"
        )
        .into());
    }
    if exit_code == 0 && (!parsed.summary_ok || parsed.summary_failed > 0) {
        return Err(format!(
            "libtest target `{target_name}` ({src_rel}) on {label} exited 0 despite reporting failures"
        )
        .into());
    }
    if exit_code != 0 && (parsed.summary_ok || parsed.summary_failed == 0) {
        return Err(format!(
            "libtest target `{target_name}` ({src_rel}) on {label} exited {exit_code} without reporting a libtest failure"
        )
        .into());
    }
    Ok(())
}

pub(super) fn strip_ansi(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            clean.push(c);
        }
    }
    clean
}

/// Detect rustc/rustdoc/Cargo compilation or runner-launch errors (including
/// doctest compilation failures and missing target runners) in ANSI-stripped
/// command output.
pub(super) fn output_has_compile_or_runner_failure(clean: &str) -> bool {
    clean.contains("Couldn't compile the test")
        || clean.contains("Couldn't run the test")
        || clean.contains("Couldn't generate the test")
        || clean.contains("error: could not compile ")
        || clean.contains("error: failed to compile ")
        || clean.contains("error: aborting due to ")
        || clean.contains("could not execute process")
        || clean.contains("never executed")
}

/// Require affirmative evidence that at least one test executed and failed
/// (matching libtest/rustdoc's `test result: FAILED. X passed; Y failed;`
/// summary with `Y >= 1`).
pub(super) fn output_has_test_failure(clean: &str) -> bool {
    clean.lines().any(|line| {
        let Some(rest) = line.trim().strip_prefix("test result: FAILED.") else {
            return false;
        };
        rest.split(';').any(|part| {
            let mut words = part.split_whitespace();
            matches!(
                (words.next().and_then(|n| n.parse::<usize>().ok()), words.next()),
                (Some(n), Some("failed")) if n > 0
            )
        })
    })
}

enum SingleState {
    Idle,
    Running {
        expected: usize,
        passed: usize,
        failed: usize,
        ignored: usize,
    },
    InFailures {
        expected: usize,
        passed: usize,
        failed: usize,
        ignored: usize,
        last_summary: Option<(bool, usize, usize, usize)>,
    },
    Done,
}

fn parse_running_header(line: &str) -> Option<usize> {
    let rest = line.strip_prefix("running ")?;
    let mut words = rest.split_whitespace();
    let count: usize = words.next()?.parse().ok()?;
    let unit = words.next()?;
    if matches!(unit, "test" | "tests") && words.next().is_none() {
        Some(count)
    } else {
        None
    }
}

fn parse_summary_counts(rest: &str) -> (usize, usize, usize) {
    let (mut passed, mut failed, mut ignored) = (0usize, 0usize, 0usize);
    for part in rest.split(';') {
        let mut words = part.split_whitespace();
        if let (Some(n), Some(kind)) = (
            words.next().and_then(|s| s.parse::<usize>().ok()),
            words.next(),
        ) {
            match kind {
                "passed" => passed = passed.saturating_add(n),
                "failed" => failed = failed.saturating_add(n),
                "ignored" => ignored = ignored.saturating_add(n),
                _ => {}
            }
        }
    }
    (passed, failed, ignored)
}

/// Parse stdout of ONE isolated libtest or `rustdoc --test` process.
///
/// Because each test binary runs in its own isolated capture, a single process
/// produces at most one `running N tests` section. Once `failures:` is entered,
/// the parser NEVER transitions back to `Idle` or `Running`; it ignores all
/// captured test stdout inside `failures:` and reconciles only the final
/// `test result:` line at the end of stdout against the exact per-test outcomes
/// recorded before `failures:`.
pub(super) fn parse_single_libtest_stdout(stream: &str) -> SingleLibtestOutput {
    let mut out = SingleLibtestOutput::default();
    let mut state = SingleState::Idle;

    for line in stream.lines() {
        let trimmed = line.trim();
        let summary = if let Some(rest) = trimmed.strip_prefix("test result: ok.") {
            Some((true, rest))
        } else {
            trimmed
                .strip_prefix("test result: FAILED.")
                .map(|rest| (false, rest))
        };

        match &mut state {
            SingleState::Idle => {
                if let Some(expected) = parse_running_header(trimmed) {
                    state = SingleState::Running {
                        expected,
                        passed: 0,
                        failed: 0,
                        ignored: 0,
                    };
                } else if summary.is_some() {
                    out.reconciliation_error.get_or_insert_with(|| {
                        "saw `test result:` without preceding `running N tests` header".to_owned()
                    });
                }
            }
            SingleState::Running {
                expected,
                passed,
                failed,
                ignored,
            } => {
                if trimmed == "failures:" {
                    state = SingleState::InFailures {
                        expected: *expected,
                        passed: *passed,
                        failed: *failed,
                        ignored: *ignored,
                        last_summary: None,
                    };
                    continue;
                }
                if let Some((is_ok, rest)) = summary {
                    let (s_passed, s_failed, s_ignored) = parse_summary_counts(rest);
                    out.summary_saw_any = true;
                    out.summary_ok = is_ok;
                    out.summary_passed = s_passed;
                    out.summary_failed = s_failed;
                    out.ignored = s_ignored;
                    if s_passed != *passed
                        || s_failed != *failed
                        || s_ignored != *ignored
                        || s_passed + s_failed + s_ignored != *expected
                    {
                        out.reconciliation_error.get_or_insert_with(|| {
                            format!(
                                "section expected {expected} tests (observed {passed} ok, {failed} failed, {ignored} ignored) vs summary ({s_passed} passed, {s_failed} failed, {s_ignored} ignored)"
                            )
                        });
                    }
                    state = SingleState::Done;
                    continue;
                }
                if parse_running_header(trimmed).is_some() {
                    out.reconciliation_error.get_or_insert_with(|| {
                        "unexpected second `running N tests` header inside single test process"
                            .to_owned()
                    });
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("test ")
                    && let Some((raw_name, status)) = rest.rsplit_once(" ... ")
                {
                    let status = status.trim();
                    let raw_name = raw_name
                        .strip_suffix(" - should panic")
                        .unwrap_or(raw_name)
                        .trim();
                    let norm_name = normalize_libtest_name(raw_name);
                    if status == "ok" {
                        *passed += 1;
                        *out.passed.entry(norm_name).or_insert(0) += 1;
                    } else if status == "FAILED" {
                        *failed += 1;
                        *out.failed.entry(norm_name).or_insert(0) += 1;
                    } else if status == "ignored" || status.starts_with("ignored,") {
                        *ignored += 1;
                    }
                }
            }
            SingleState::InFailures { last_summary, .. } => {
                if let Some((is_ok, rest)) = summary {
                    let (s_passed, s_failed, s_ignored) = parse_summary_counts(rest);
                    *last_summary = Some((is_ok, s_passed, s_failed, s_ignored));
                }
            }
            SingleState::Done => {
                if parse_running_header(trimmed).is_some() || summary.is_some() {
                    out.reconciliation_error.get_or_insert_with(|| {
                        "unexpected trailing libtest section inside single test process".to_owned()
                    });
                }
            }
        }
    }

    match state {
        SingleState::Done => {}
        SingleState::InFailures {
            expected,
            passed,
            failed,
            ignored,
            last_summary: Some((is_ok, s_passed, s_failed, s_ignored)),
        } => {
            out.summary_saw_any = true;
            out.summary_ok = is_ok;
            out.summary_passed = s_passed;
            out.summary_failed = s_failed;
            out.ignored = s_ignored;
            if s_passed != passed
                || s_failed != failed
                || s_ignored != ignored
                || s_passed + s_failed + s_ignored != expected
            {
                out.reconciliation_error.get_or_insert_with(|| {
                    format!(
                        "section expected {expected} tests (observed {passed} ok, {failed} failed, {ignored} ignored) vs final summary ({s_passed} passed, {s_failed} failed, {s_ignored} ignored)"
                    )
                });
            }
        }
        SingleState::InFailures {
            last_summary: None, ..
        }
        | SingleState::Running { .. } => {
            out.reconciliation_error
                .get_or_insert_with(|| "unterminated libtest `running N tests` section".to_owned());
        }
        SingleState::Idle => {}
    }

    out
}

fn normalize_libtest_name(raw: &str) -> String {
    let trimmed = raw
        .strip_suffix(" - compile")
        .or_else(|| raw.strip_suffix(" - compile fail"))
        .unwrap_or(raw);
    if let Some((file_part, tail)) = trimmed.split_once(" - ")
        && tail.ends_with(')')
        && let Some((item_part, line_part)) = tail
            .rsplit_once(" (line ")
            .or_else(|| tail.strip_prefix("(line ").map(|line_tail| ("", line_tail)))
        && line_part[..line_part.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_digit())
    {
        return cargo_inspect::doctest_display_key(file_part.trim(), item_part.trim());
    }
    raw.to_owned()
}
