//! Target-qualified runtime verification for `cn attest judge-negative`.
//!
//! Validates compile-config signatures (`CFG|...`), per-tree artifact BLAKE3
//! hashes (`src_hash`, `manifest_hash`, `exe_hash`), and isolated piped
//! per-process test/doctest records across `base_tree`, deletion controls,
//! `negative`, and `head_tree`.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::libtest::{
    SingleLibtestOutput, output_has_compile_or_runner_failure, parse_libtest_stdout, strip_ansi,
};
use super::wrap::{RecordedBinary, RecordedRun};
use crate::Result;
use conary_github::attest::ci::cargo_inspect::{
    self, CargoVerification, DocTargetExpectation, DocTargetKey, TargetExpectation, TargetKey,
};

/// Result of executing `--build` + `--run` on a single materialized tree.
pub(super) struct TreeExecution {
    pub passed: bool,
    pub compile_configs: BTreeSet<String>,
    pub bins: Vec<RecordedBinary>,
    pub runs: Vec<RecordedRun>,
}

/// Target-qualified passing test identities observed on `head_tree`, used to
/// prove that at least one test that failed on `negative` executed and passed
/// with the exact same target identity on `head`.
#[derive(Default)]
pub(super) struct HeadPassRecord {
    pub passed_libtests: BTreeSet<(TargetKey, String)>,
    pub passed_harness_false: BTreeSet<TargetKey>,
    pub passed_doctests: BTreeSet<(DocTargetKey, String)>,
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

/// Verify that every compiled binary recorded on `label` actually compiled
/// sources matching this exact tree's git blobs (rejects `--build` switching
/// checkouts to another tree).
fn verify_compiled_blob_hashes(
    label: &str,
    bins: &[RecordedBinary],
    expected_file_hashes: &BTreeMap<String, String>,
) -> Result<()> {
    if expected_file_hashes.is_empty() {
        return Ok(());
    }
    for bin in bins {
        let mut checks: Vec<(&str, &str)> = Vec::new();
        if !bin.src_file.is_empty() && !bin.src_hash.is_empty() {
            checks.push((bin.src_file.as_str(), bin.src_hash.as_str()));
        }
        for (dep_rel, dep_hash) in &bin.dep_hashes {
            checks.push((dep_rel.as_str(), dep_hash.as_str()));
        }
        for (raw_rel, observed_hash) in checks {
            let norm_src = cargo_inspect::normalize_slash_path(raw_rel);
            let matching_expected: Vec<&String> = expected_file_hashes
                .iter()
                .filter(|(rel, _)| *rel == &norm_src || rel.ends_with(&format!("/{norm_src}")))
                .map(|(_, h)| h)
                .collect();
            if !matching_expected.is_empty()
                && !matching_expected.iter().any(|h| *h == observed_hash)
            {
                return Err(format!(
                    "compiled source `{raw_rel}` (crate `{}`) on {label} does not match the exact git blob of tree {label}; refusing execution against a different checkout",
                    bin.crate_name
                )
                .into());
            }
        }
    }
    Ok(())
}

/// Verify that every active libtest target, custom `harness = false` target,
/// and active doctest package executed and passed cleanly on `label` (`base`,
/// deletion control, or `head`), strictly bound to THIS tree's artifacts.
#[allow(clippy::too_many_arguments)]
pub(super) fn verify_tree_pass_run(
    label: &str,
    targets: &BTreeMap<TargetKey, TargetExpectation>,
    doctests: &BTreeMap<DocTargetKey, DocTargetExpectation>,
    expected_configs: &BTreeSet<String>,
    expected_file_hashes: &BTreeMap<String, String>,
    exec: &TreeExecution,
    earlier_bins_by_hash: &BTreeMap<String, RecordedBinary>,
) -> Result<HeadPassRecord> {
    verify_compile_configs(label, &exec.compile_configs, expected_configs)?;
    verify_compiled_blob_hashes(label, &exec.bins, expected_file_hashes)?;

    let mut pass_record = HeadPassRecord::default();
    let mut covered_targets: BTreeSet<TargetKey> = BTreeSet::new();
    let mut covered_doc_targets: BTreeSet<DocTargetKey> = BTreeSet::new();

    for rec in &exec.runs {
        match rec {
            RecordedRun::Test {
                exe,
                exe_hash,
                exit_code,
                stdout,
                stderr,
                ..
            } => {
                let (key, exp) = resolve_test_target(
                    label,
                    exe,
                    exe_hash,
                    targets,
                    &exec.bins,
                    earlier_bins_by_hash,
                )?;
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
                    let parsed = parse_libtest_stdout(&clean_out, false);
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
                src,
                src_hash,
                manifest_dir,
                manifest_hash,
                exit_code,
                stdout,
                stderr,
            } => {
                let (doc_key, exp) = resolve_doc_target(
                    label,
                    crate_name,
                    src,
                    src_hash,
                    manifest_dir,
                    manifest_hash,
                    doctests,
                )?;
                let clean_out = strip_ansi(stdout.as_bytes());
                let clean_err = strip_ansi(stderr.as_bytes());
                if *exit_code != 0
                    || output_has_compile_or_runner_failure(&clean_out)
                    || output_has_compile_or_runner_failure(&clean_err)
                {
                    return Err(format!(
                        "doctests for crate `{}` ({}) failed or errored on {label} (exit {exit_code})",
                        doc_key.crate_name, doc_key.manifest_rel
                    )
                    .into());
                }
                let parsed = parse_libtest_stdout(&clean_out, true);
                validate_libtest_process(
                    label,
                    &doc_key.crate_name,
                    &doc_key.manifest_rel,
                    *exit_code,
                    &parsed,
                )?;
                if parsed.passed != exp.active_doctests || !parsed.failed.is_empty() {
                    return Err(format!(
                        "doctests for crate `{}` ({}) on {label} passed {:?} instead of expected {:?}",
                        doc_key.crate_name,
                        doc_key.manifest_rel,
                        parsed.passed,
                        exp.active_doctests
                    )
                    .into());
                }
                covered_doc_targets.insert(doc_key.clone());
                for doc_disp in exp.active_doctests.keys() {
                    pass_record
                        .passed_doctests
                        .insert((doc_key.clone(), doc_disp.clone()));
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
    for (doc_key, exp) in doctests {
        if !exp.active_doctests.is_empty() && !covered_doc_targets.contains(doc_key) {
            return Err(format!(
                "required doctests for crate `{}` ({}) did not execute on {label}; refusing incomplete test execution",
                doc_key.crate_name, doc_key.manifest_rel
            )
            .into());
        }
    }

    Ok(pass_record)
}

/// Verify exact per-target coverage, blob binding, and target-qualified
/// failure attribution on the signed `negative_tree`.
pub(super) fn verify_negative_run(
    v: &CargoVerification,
    neg_exec: &TreeExecution,
    head_pass: &HeadPassRecord,
    earlier_bins_by_hash: &BTreeMap<String, RecordedBinary>,
) -> Result<()> {
    verify_compile_configs(
        "negative",
        &neg_exec.compile_configs,
        &v.neg_compile_configs,
    )?;
    verify_compiled_blob_hashes("negative", &neg_exec.bins, &v.neg_prod_hashes)?;

    let mut covered_targets: BTreeSet<TargetKey> = BTreeSet::new();
    let mut covered_doc_targets: BTreeSet<DocTargetKey> = BTreeSet::new();
    let mut failed_libtests: BTreeSet<(TargetKey, String)> = BTreeSet::new();
    let mut failed_harness_false: BTreeSet<TargetKey> = BTreeSet::new();
    let mut failed_doctests: BTreeSet<(DocTargetKey, String)> = BTreeSet::new();

    for rec in &neg_exec.runs {
        match rec {
            RecordedRun::Test {
                exe,
                exe_hash,
                exit_code,
                stdout,
                stderr,
                ..
            } => {
                let (key, exp) = resolve_test_target(
                    "negative",
                    exe,
                    exe_hash,
                    &v.neg_targets,
                    &neg_exec.bins,
                    earlier_bins_by_hash,
                )?;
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
                    let parsed = parse_libtest_stdout(&clean_out, false);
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
                src,
                src_hash,
                manifest_dir,
                manifest_hash,
                exit_code,
                stdout,
                stderr,
            } => {
                let (doc_key, exp) = resolve_doc_target(
                    "negative",
                    crate_name,
                    src,
                    src_hash,
                    manifest_dir,
                    manifest_hash,
                    &v.neg_doctests,
                )?;
                let clean_out = strip_ansi(stdout.as_bytes());
                let clean_err = strip_ansi(stderr.as_bytes());
                if output_has_compile_or_runner_failure(&clean_out)
                    || output_has_compile_or_runner_failure(&clean_err)
                {
                    return Err(format!(
                        "doctests for crate `{}` ({}) reported a compile or runner error on negative",
                        doc_key.crate_name, doc_key.manifest_rel
                    )
                    .into());
                }
                let parsed = parse_libtest_stdout(&clean_out, true);
                validate_libtest_process(
                    "negative",
                    &doc_key.crate_name,
                    &doc_key.manifest_rel,
                    *exit_code,
                    &parsed,
                )?;
                let mut executed: BTreeMap<String, usize> = BTreeMap::new();
                for (name, &c) in &parsed.passed {
                    *executed.entry(name.clone()).or_insert(0) += c;
                }
                for (name, &c) in &parsed.failed {
                    *executed.entry(name.clone()).or_insert(0) += c;
                    failed_doctests.insert((doc_key.clone(), name.clone()));
                }
                if executed != exp.active_doctests {
                    return Err(format!(
                        "doctests for crate `{}` ({}) on negative executed {:?} instead of expected {:?}",
                        doc_key.crate_name, doc_key.manifest_rel, executed, exp.active_doctests
                    )
                    .into());
                }
                covered_doc_targets.insert(doc_key);
            }
        }
    }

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
    for (doc_key, exp) in &v.neg_doctests {
        if !exp.active_doctests.is_empty() && !covered_doc_targets.contains(doc_key) {
            return Err(format!(
                "active doctests for crate `{}` ({}) on the signed negative tree did not execute",
                doc_key.crate_name, doc_key.manifest_rel
            )
            .into());
        }
    }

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

fn match_binary_to_target<'a>(
    bin: &RecordedBinary,
    targets: &'a BTreeMap<TargetKey, TargetExpectation>,
) -> Vec<(&'a TargetKey, &'a TargetExpectation)> {
    let norm_src = cargo_inspect::normalize_slash_path(&bin.src_file);
    let norm_manifest = cargo_inspect::normalize_slash_path(&bin.manifest_dir);
    targets
        .iter()
        .filter(|(k, exp)| {
            if exp.crate_name != bin.crate_name || exp.is_harness_false == bin.is_test {
                return false;
            }
            if !norm_src.is_empty() {
                let src_ok = norm_src == exp.ws_src_rel
                    || norm_src == exp.src_rel
                    || norm_src == exp.canon_src_rel
                    || norm_src.ends_with(&format!("/{}", exp.ws_src_rel))
                    || norm_src.ends_with(&format!("/{}", exp.src_rel));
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
        .collect()
}

fn resolve_test_target<'a>(
    label: &str,
    exe: &str,
    exe_hash: &str,
    targets: &'a BTreeMap<TargetKey, TargetExpectation>,
    tree_bins: &[RecordedBinary],
    earlier_bins_by_hash: &BTreeMap<String, RecordedBinary>,
) -> Result<(TargetKey, &'a TargetExpectation)> {
    let fname = Path::new(exe)
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("unparseable test executable path `{exe}` on {label}"))?;
    let stem = fname.strip_suffix(".exe").unwrap_or(fname);
    if exe_hash.is_empty() {
        return Err(format!("could not hash executed test binary `{exe}` on {label}").into());
    }

    // 1. Prefer a binary compiled during THIS tree's `--build`/`--run` with
    //    the exact executed BLAKE3 hash.
    let from_this_tree = tree_bins
        .iter()
        .rev()
        .find(|b| b.exe_hash == exe_hash && b.exe_stem == stem);

    let (bin, came_from_this_tree) = match from_this_tree {
        Some(b) => (b, true),
        None => {
            // Allow an unchanged binary from a shared `CARGO_TARGET_DIR` ONLY
            // if THIS tree did NOT compile a fresher binary for the same target
            // AND the binary's source & manifest BLAKE3 hashes match THIS tree.
            let Some(prev) = earlier_bins_by_hash.get(exe_hash) else {
                return Err(format!(
                    "executed test binary `{fname}` (hash {exe_hash}) on {label} was not compiled for tree {label}; refusing stale or cross-tree executable"
                )
                .into());
            };
            (prev, false)
        }
    };

    let matches = match_binary_to_target(bin, targets);
    let (key, exp) = match matches.as_slice() {
        [(k, exp)] => ((*k).clone(), *exp),
        [] => {
            return Err(format!(
                "executed test binary `{fname}` (crate `{}`, src `{}`) on {label} does not match any expected Cargo target",
                bin.crate_name, bin.src_file
            )
            .into());
        }
        _ => {
            return Err(format!(
                "executed test binary `{fname}` (crate `{}`, src `{}`) on {label} matched multiple Cargo targets ambiguously",
                bin.crate_name, bin.src_file
            )
            .into());
        }
    };

    // If THIS tree compiled a binary for `key`, executing an older tree's
    // binary with a different hash (`wrongtree`) must always fail closed.
    if !came_from_this_tree {
        let this_tree_compiled_key = tree_bins.iter().any(|tb| {
            let m = match_binary_to_target(tb, targets);
            m.len() == 1 && m[0].0 == &key
        });
        if this_tree_compiled_key {
            return Err(format!(
                "executed test binary `{fname}` on {label} does not match the freshly compiled binary for target `{}` ({}) on tree {label}; refusing cross-tree executable",
                key.name, exp.src_rel
            )
            .into());
        }
    }

    if !exp.src_hash.is_empty() && bin.src_hash != exp.src_hash {
        return Err(format!(
            "executed test target `{}` ({}) on {label} was compiled from different source bytes than tree {label}",
            key.name, exp.src_rel
        )
        .into());
    }
    if !exp.manifest_hash.is_empty() && bin.manifest_hash != exp.manifest_hash {
        return Err(format!(
            "executed test target `{}` ({}) on {label} was compiled with a different Cargo.toml than tree {label}",
            key.name, exp.src_rel
        )
        .into());
    }

    Ok((key, exp))
}

#[allow(clippy::too_many_arguments)]
fn resolve_doc_target<'a>(
    label: &str,
    crate_name: &str,
    src: &str,
    src_hash: &str,
    manifest_dir: &str,
    manifest_hash: &str,
    doctests: &'a BTreeMap<DocTargetKey, DocTargetExpectation>,
) -> Result<(DocTargetKey, &'a DocTargetExpectation)> {
    let norm_src = cargo_inspect::normalize_slash_path(src);
    let norm_manifest = cargo_inspect::normalize_slash_path(manifest_dir);
    let matches: Vec<(&DocTargetKey, &DocTargetExpectation)> = doctests
        .iter()
        .filter(|(k, exp)| {
            if k.crate_name != crate_name {
                return false;
            }
            if !norm_manifest.is_empty() {
                if let Some(parent) = Path::new(&k.manifest_rel).parent().and_then(|p| p.to_str())
                    && !parent.is_empty()
                {
                    let dir_ok =
                        norm_manifest == parent || norm_manifest.ends_with(&format!("/{parent}"));
                    if !dir_ok {
                        return false;
                    }
                } else if !exp.ws_src_rel.is_empty() && !norm_src.is_empty() {
                    let src_ok = norm_src == exp.ws_src_rel
                        || norm_src == exp.src_rel
                        || norm_src.ends_with(&format!("/{}", exp.ws_src_rel));
                    if !src_ok {
                        return false;
                    }
                }
            } else if !exp.ws_src_rel.is_empty() && !norm_src.is_empty() {
                let src_ok = norm_src == exp.ws_src_rel
                    || norm_src == exp.src_rel
                    || norm_src.ends_with(&format!("/{}", exp.ws_src_rel));
                if !src_ok {
                    return false;
                }
            }
            true
        })
        .collect();

    let (key, exp) = match matches.as_slice() {
        [(k, exp)] => ((*k).clone(), *exp),
        [] => {
            return Err(format!(
                "executed doctests for crate `{crate_name}` (src `{src}`) on {label} do not match any expected Cargo package"
            )
            .into());
        }
        _ => {
            // Disambiguate by exact source path when multiple packages share a
            // crate name and one sits at the workspace root.
            let narrowed: Vec<(&DocTargetKey, &DocTargetExpectation)> = matches
                .into_iter()
                .filter(|(_, exp)| {
                    norm_src == exp.ws_src_rel
                        || norm_src == exp.src_rel
                        || norm_src.ends_with(&format!("/{}", exp.src_rel))
                })
                .collect();
            match narrowed.as_slice() {
                [(k, exp)] => ((*k).clone(), *exp),
                _ => {
                    return Err(format!(
                        "executed doctests for crate `{crate_name}` (src `{src}`) on {label} matched multiple Cargo packages ambiguously"
                    )
                    .into());
                }
            }
        }
    };

    if !exp.src_hash.is_empty() && src_hash != exp.src_hash {
        return Err(format!(
            "executed doctests for crate `{}` ({}) on {label} read different source bytes than tree {label}",
            key.crate_name, key.manifest_rel
        )
        .into());
    }
    if !exp.manifest_hash.is_empty() && manifest_hash != exp.manifest_hash {
        return Err(format!(
            "executed doctests for crate `{}` ({}) on {label} used a different Cargo.toml than tree {label}",
            key.crate_name, key.manifest_rel
        )
        .into());
    }

    Ok((key, exp))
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
