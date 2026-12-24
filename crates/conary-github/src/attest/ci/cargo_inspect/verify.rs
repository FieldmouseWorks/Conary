//! Snapshot invariant verification across `base_tree`, `negative`, and
//! `head_tree`.
use std::collections::{BTreeMap, BTreeSet};

use super::super::{Plan, Result};
use super::doc_surface::{analyze_rs_doc_surface, rs_doc_surface_unchanged};
use super::{CargoVerification, DocTargetKey, TargetKey, TreeSnapshot};

/// Verify all compiler-backed negative-run invariants across previously
/// inspected snapshots of `base_tree`, `negative` (when `plan.tree` is `Some`),
/// and `head_tree`.
pub fn verify_snapshots(
    plan: &Plan,
    base: &TreeSnapshot,
    negative: Option<&TreeSnapshot>,
    head: &TreeSnapshot,
) -> Result<CargoVerification> {
    let changed_non_test: BTreeSet<&str> = plan.non_test_paths.iter().map(String::as_str).collect();
    let changed_test: BTreeSet<&str> = plan.test_paths.iter().map(String::as_str).collect();

    // 1. Check production/test path overlap unconditionally (even when only
    //    paths matching `TESTS` globs changed): a file under `tests/` compiled
    //    or read by production code (`include!`, `include_str!`, `#[path]`,
    //    `build.rs`, intermediate symlink, path-dependency manifest, or dual
    //    target) cannot be treated as test-only.
    for path in &changed_test {
        if base.is_prod_input(path) || head.is_prod_input(path) {
            return Err(format!(
                "changed test path `{path}` is also compiled or read as a production input (including `include!`/`include_str!`/`build.rs`, path dependency, or intermediate symlink); separate test fixtures from production inputs so the negative tree does not mutate production code"
            )
            .into());
        }
    }

    // 1b. Verify that overlaying `plan.test_paths` onto `base_tree` never
    //     alters production compilation (`prod_mir`) or `build.rs` outputs.
    if let Some(neg) = negative {
        if base.build_script_outputs != neg.build_script_outputs {
            return Err(
                "overlaying changed test paths onto base altered Cargo build-script outputs; separate test files from inputs read by `build.rs`".into(),
            );
        }
        if base.prod_mir != neg.prod_mir {
            return Err(
                "overlaying changed test paths onto base altered production MIR; test paths must not change production code behavior".into(),
            );
        }
    } else if changed_non_test.is_empty() && !changed_test.is_empty() {
        if base.build_script_outputs != head.build_script_outputs {
            return Err(
                "changed test paths altered Cargo build-script outputs; separate test files from inputs read by `build.rs`".into(),
            );
        }
        if base.prod_mir != head.prod_mir {
            return Err(
                "changed test paths altered production MIR; test-only revisions must not change production code behavior".into(),
            );
        }
    }

    let base_targets = base.target_expectations();
    let head_targets = head.target_expectations();
    let neg_targets = negative
        .map(TreeSnapshot::target_expectations)
        .unwrap_or_default();

    let base_doctests = base.doctest_expectations();
    let head_doctests = head.doctest_expectations();
    let neg_doctests = negative
        .map(TreeSnapshot::doctest_expectations)
        .unwrap_or_default();

    let base_active_tests = base.active_test_multiset();
    let head_active_tests = head.active_test_multiset();
    let neg_active_tests = negative
        .map(TreeSnapshot::active_test_multiset)
        .unwrap_or_default();

    // Pure test-only revision: no negative run is needed, though callers still
    // run the head positive control.
    if changed_non_test.is_empty() {
        return Ok(CargoVerification {
            base_targets,
            neg_targets,
            head_targets,
            base_doctests,
            neg_doctests,
            head_doctests,
            base_prod_hashes: base.compiled_file_hashes.clone(),
            neg_prod_hashes: negative
                .map(|n| n.compiled_file_hashes.clone())
                .unwrap_or_default(),
            head_prod_hashes: head.compiled_file_hashes.clone(),
            base_active_tests,
            head_active_tests,
            neg_active_tests,
            has_changed_harness_false: false,
            base_compile_configs: base.test_compile_configs.clone(),
            neg_compile_configs: negative
                .map(|n| n.test_compile_configs.clone())
                .unwrap_or_default(),
            head_compile_configs: head.test_compile_configs.clone(),
        });
    }

    // For pure byte-identical integration-test moves (`tests/a.rs` -> `tests/b.rs`)
    // on a `none` plan, map the moved head target key back to its active base
    // target key only when both targets have identical tests, ignored set, and MIR.
    let moved_target_map = if negative.is_none() {
        pure_moved_integration_targets(plan, base, head)
    } else {
        BTreeMap::new()
    };
    let map_head_key = |k: &TargetKey| -> TargetKey {
        moved_target_map
            .get(k)
            .map(|(old_key, _)| old_key.clone())
            .unwrap_or_else(|| k.clone())
    };

    let base_active_set: BTreeSet<(TargetKey, String)> = base
        .tests
        .iter()
        .filter(|t| !base.ignored_tests.contains(*t))
        .cloned()
        .collect();
    let head_active_set: BTreeSet<(TargetKey, String)> = head
        .tests
        .iter()
        .filter(|t| !head.ignored_tests.contains(*t))
        .map(|(k, n)| (map_head_key(k), n.clone()))
        .collect();
    let head_all_set: BTreeSet<(TargetKey, String)> = head
        .tests
        .iter()
        .map(|(k, n)| (map_head_key(k), n.clone()))
        .collect();
    let head_ignored_set: BTreeSet<(TargetKey, String)> = head
        .ignored_tests
        .iter()
        .map(|(k, n)| (map_head_key(k), n.clone()))
        .collect();

    let head_active_docs = head.active_doctest_counts();
    let base_active_docs = base.active_doctest_counts();

    // 2. Reject newly added `#[ignore]`d tests or doctests alongside non-test
    //    changes.
    let added_ignored: Vec<String> = head_ignored_set
        .difference(&base.ignored_tests)
        .take(5)
        .map(|(t, n)| format!("{}::{}", t.name, n))
        .collect();
    if !added_ignored.is_empty() {
        return Err(format!(
            "head introduces newly `#[ignore]`d Rust test(s) ({}) alongside non-test changes; newly added tests must execute rather than be ignored",
            added_ignored.join(", ")
        )
        .into());
    }
    let added_ignored_docs: Vec<String> = head
        .ignored_doctests
        .iter()
        .filter(|(k, hc)| **hc > base.ignored_doctests.get(*k).copied().unwrap_or(0))
        .take(5)
        .map(|((dt, f, item), _)| format!("{}: {f} - {item}", dt.crate_name))
        .collect();
    if !added_ignored_docs.is_empty() {
        return Err(format!(
            "head introduces newly ignored doctest(s) ({}) alongside non-test changes",
            added_ignored_docs.join(", ")
        )
        .into());
    }

    // 3. No added or newly-activated tests/doctests/custom-harnesses may escape
    //    negative verification, and no added or modified negative test or custom
    //    harness may disappear or become `#[ignore]` on head (target-qualified!).
    let added_tests: Vec<&(TargetKey, String)> = head_all_set.difference(&base.tests).collect();
    let newly_active_tests: Vec<&(TargetKey, String)> =
        head_active_set.difference(&base_active_set).collect();
    let added_doctests: Vec<(&(DocTargetKey, String, String), usize)> = head_active_docs
        .iter()
        .filter_map(|(k, &hc)| {
            let bc = base_active_docs.get(k).copied().unwrap_or(0);
            (hc > bc).then_some((k, hc))
        })
        .collect();
    let added_harness_false: Vec<&TargetKey> = head
        .harness_false
        .keys()
        .filter(|k| !base.harness_false.contains_key(*k))
        .collect();

    let mut has_changed_harness_false = !added_harness_false.is_empty();

    match negative {
        None => {
            if !added_tests.is_empty() || !newly_active_tests.is_empty() {
                let sample: Vec<String> = added_tests
                    .iter()
                    .chain(newly_active_tests.iter())
                    .map(|(t, n)| format!("{}::{}", t.name, n))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .take(5)
                    .collect();
                return Err(format!(
                    "head introduces or activates Rust test(s) outside dedicated test files ({}); move new tests into a dedicated test file (`tests/`, `**/tests.rs`, `**/tests/**`)",
                    sample.join(", ")
                )
                .into());
            }
            if !added_doctests.is_empty() {
                let sample: Vec<String> = added_doctests
                    .iter()
                    .take(5)
                    .map(|((dt, f, item), _)| format!("{}: {f} - {item}", dt.crate_name))
                    .collect();
                return Err(format!(
                    "head introduces or activates Rust doctest(s) ({}); move regression tests into a dedicated test file so negative verification can run them against base",
                    sample.join(", ")
                )
                .into());
            }
            if !added_harness_false.is_empty() {
                let sample: Vec<String> = added_harness_false
                    .iter()
                    .take(5)
                    .map(|t| format!("{} ({})", t.name, t.manifest_rel))
                    .collect();
                return Err(format!(
                    "head introduces or activates custom-harness test target(s) ({}); move them under a dedicated test path",
                    sample.join(", ")
                )
                .into());
            }
        }
        Some(neg) => {
            let neg_active_set: BTreeSet<(TargetKey, String)> = neg
                .tests
                .iter()
                .filter(|t| !neg.ignored_tests.contains(*t))
                .cloned()
                .collect();
            let neg_active_docs = neg.active_doctest_counts();

            let missing_tests: Vec<String> = newly_active_tests
                .iter()
                .filter(|t| !neg_active_set.contains(*t))
                .take(5)
                .map(|(t, n)| format!("{}::{}", t.name, n))
                .collect();
            if !missing_tests.is_empty() {
                return Err(format!(
                    "head introduces or activates Rust test(s) that are missing or ignored on the negative tree ({}); move them into dedicated test files so the negative run executes them",
                    missing_tests.join(", ")
                )
                .into());
            }

            let neg_modified_targets: BTreeSet<&TargetKey> = neg
                .test_only_mir
                .iter()
                .filter(|(k, neg_mir)| base.test_only_mir.get(*k) != Some(*neg_mir))
                .map(|((t, _), _)| t)
                .collect();
            let dropped_or_ignored_on_head: Vec<String> = neg_active_set
                .iter()
                .filter(|t| !base_active_set.contains(*t) || neg_modified_targets.contains(&t.0))
                .filter(|t| !head_active_set.contains(*t))
                .take(5)
                .map(|(t, n)| format!("{}::{}", t.name, n))
                .collect();
            if !dropped_or_ignored_on_head.is_empty() {
                return Err(format!(
                    "negative test(s) ({}) are dropped or `#[ignore]`d on head; every added or modified regression test must execute and pass on head",
                    dropped_or_ignored_on_head.join(", ")
                )
                .into());
            }

            for (t, deps) in &neg.harness_false {
                let changed = !base.harness_false.contains_key(t)
                    || deps.iter().any(|d| changed_test.contains(d.as_str()))
                    || neg.harness_false_mir.get(t) != base.harness_false_mir.get(t);
                if changed {
                    has_changed_harness_false = true;
                    if !head.harness_false.contains_key(t) {
                        return Err(format!(
                            "modified custom-harness test target `{}` ({}) was disabled or removed on head; every changed regression target must execute and pass on head",
                            t.name, t.manifest_rel
                        )
                        .into());
                    }
                }
            }

            let missing_doctests: Vec<String> = added_doctests
                .iter()
                .filter(|(k, hc)| neg_active_docs.get(*k).copied().unwrap_or(0) < *hc)
                .take(5)
                .map(|((dt, f, item), _)| format!("{}: {f} - {item}", dt.crate_name))
                .collect();
            if !missing_doctests.is_empty() {
                return Err(format!(
                    "head introduces or activates doctest(s) missing from the negative tree ({}); move regression tests into dedicated test files",
                    missing_doctests.join(", ")
                )
                .into());
            }
            let missing_harnesses: Vec<String> = added_harness_false
                .iter()
                .filter(|k| !neg.harness_false.contains_key(*k))
                .take(5)
                .map(|t| format!("{} ({})", t.name, t.manifest_rel))
                .collect();
            if !missing_harnesses.is_empty() {
                return Err(format!(
                    "head introduces or activates custom-harness test target(s) missing from the negative tree ({})",
                    missing_harnesses.join(", ")
                )
                .into());
            }
        }
    }

    // 4. Modified test-only source/fixture files outside dedicated test paths
    //    must never silently stay stale or skip negative runs.
    for path in &changed_non_test {
        let test_only_on_head = head.test_inputs.contains(*path) && !head.is_prod_input(path);
        let test_only_on_base = base.test_inputs.contains(*path) && !base.is_prod_input(path);
        if test_only_on_head || test_only_on_base {
            return Err(format!(
                "modified test-only source or fixture `{path}` is outside dedicated test paths (`tests/`, `**/tests.rs`, `**/tests/**`); move test helpers and fixtures under a dedicated test directory"
            )
            .into());
        }
    }

    // 5. Modified inputs of any `harness = false` test target outside dedicated
    //    test paths cannot be verified by libtest `--list` or isolated in `negative`.
    for (target, deps) in base.harness_false.iter().chain(head.harness_false.iter()) {
        for dep in deps {
            if changed_non_test.contains(dep.as_str()) {
                return Err(format!(
                    "modified non-test file `{dep}` is compiled into custom-harness test target `{}` ({}); move custom test harnesses and their helpers under `tests/`",
                    target.name, target.manifest_rel
                )
                .into());
            }
        }
    }

    // 6. Reject modifications to non-test files containing doctests (or
    //    external inputs / Cargo config of THAT specific package when it uses
    //    dynamic docs such as `#[doc = include_str!(...)]` or `env!(...)`).
    for path in &changed_non_test {
        if base.doctest_files.contains(*path) || head.doctest_files.contains(*path) {
            let safe_unchanged_rs = path.ends_with(".rs")
                && base.doctests == head.doctests
                && base.ignored_doctests == head.ignored_doctests
                && matches!(
                    (base.doc_file_sources.get(*path), head.doc_file_sources.get(*path)),
                    (Some(b), Some(h)) if rs_doc_surface_unchanged(b, h)
                );
            if !safe_unchanged_rs {
                return Err(format!(
                    "modified non-test file `{path}` contains Rust doctests whose doc surface changed; move regression tests into a dedicated test file so negative verification can run them against base"
                )
                .into());
            }
        }
    }
    check_external_doctest_inputs(base, head, &changed_non_test)?;

    // 7. Compare BOTH `head.test_only_mir` AND `head.harness_false_mir` against
    //    `baseline = negative.unwrap_or(base)` (catching `custcfg`, `custnone`,
    //    inline test edits, and `#[cfg(test)]` helper mutations).
    let baseline = negative.unwrap_or(base);
    for ((target, sym), head_mir) in &head.test_only_mir {
        let mapped = (map_head_key(target), sym.clone());
        let comparable_head_mir = match moved_target_map.get(target) {
            Some((_, replacements)) => apply_source_replacements(head_mir, replacements),
            None => head_mir.clone(),
        };
        match baseline.test_only_mir.get(&mapped) {
            Some(base_mir) if base_mir == &comparable_head_mir => {}
            _ => {
                return Err(format!(
                    "modified non-test code altered test-only Rust item `{sym}` in target `{}` ({}); move tests and `#[cfg(test)]` helpers into dedicated test files (`tests/`, `**/tests.rs`, `**/tests/**`)",
                    target.name, target.manifest_rel
                )
                .into());
            }
        }
    }
    for (target, head_blocks) in &head.harness_false_mir {
        let mapped = map_head_key(target);
        match baseline.harness_false_mir.get(&mapped) {
            Some(base_blocks) if base_blocks == head_blocks => {}
            _ => {
                return Err(format!(
                    "modified non-test code or Cargo feature configuration altered custom-harness test target `{}` ({}); custom-harness assertions must match between baseline and head",
                    target.name, target.manifest_rel
                )
                .into());
            }
        }
    }
    let mapped_head_test_only: BTreeSet<(TargetKey, String)> = head
        .test_only_mir
        .keys()
        .map(|(t, s)| (map_head_key(t), s.clone()))
        .collect();
    for (key, base_mir) in &baseline.test_only_mir {
        if !mapped_head_test_only.contains(key)
            && let Some(promoted_mir) = head.prod_mir.get(key)
            && promoted_mir != base_mir
        {
            return Err(format!(
                "modified non-test code promoted and altered `#[cfg(test)]` item `{}` in target `{}` ({}); move test helpers into dedicated test files",
                key.1, key.0.name, key.0.manifest_rel
            )
            .into());
        }
    }

    Ok(CargoVerification {
        base_targets,
        neg_targets,
        head_targets,
        base_doctests,
        neg_doctests,
        head_doctests,
        base_prod_hashes: base.compiled_file_hashes.clone(),
        neg_prod_hashes: negative
            .map(|n| n.compiled_file_hashes.clone())
            .unwrap_or_default(),
        head_prod_hashes: head.compiled_file_hashes.clone(),
        base_active_tests,
        head_active_tests,
        neg_active_tests,
        has_changed_harness_false,
        base_compile_configs: base.test_compile_configs.clone(),
        neg_compile_configs: negative
            .map(|n| n.test_compile_configs.clone())
            .unwrap_or_default(),
        head_compile_configs: head.test_compile_configs.clone(),
    })
}

fn is_cargo_config_path(path: &str) -> bool {
    path == ".cargo/config"
        || path == ".cargo/config.toml"
        || path.ends_with("/.cargo/config")
        || path.ends_with("/.cargo/config.toml")
}

/// Package-scoped dynamic-doc guard: only when a SPECIFIC doctest target
/// (`DocTargetKey`) uses dynamic documentation (`#[doc = include_str!(...)]`,
/// `#[doc = concat!(..., env!(...))]`, or non-exempt macros), reject changes to
/// THAT package's production inputs, its manifest, workspace config, or
/// `.cargo/config*` files — without leaking restrictions to unrelated packages
/// in the same workspace.
fn check_external_doctest_inputs(
    base: &TreeSnapshot,
    head: &TreeSnapshot,
    changed_non_test: &BTreeSet<&str>,
) -> Result<()> {
    for snap in [base, head] {
        for (doc_key, doc_files) in &snap.doctest_files_by_target {
            let target_has_dynamic_doc = doc_files.iter().any(|rel| {
                snap.doc_file_sources
                    .get(rel)
                    .is_some_and(|src| analyze_rs_doc_surface(src).has_dynamic_doc)
            });
            if !target_has_dynamic_doc {
                continue;
            }
            // Reject any `.cargo/config*` (drives `env!(...)` via `[env]`) or
            // this target's own `Cargo.toml` (drives `env!("CARGO_PKG_*")`).
            for path in changed_non_test {
                if is_cargo_config_path(path) || *path == doc_key.manifest_rel {
                    return Err(format!(
                        "modified non-test file `{path}` can alter dynamic doctest expansion in crate `{}` ({}); move regression tests into a dedicated test file so negative verification can run them against base",
                        doc_key.crate_name, doc_key.manifest_rel
                    )
                    .into());
                }
            }
            // Reject any external `.d` input compiled into THIS specific package's lib target.
            for (target, deps) in &snap.target_prod_inputs {
                if target.manifest_rel != doc_key.manifest_rel
                    || target.name.replace('-', "_") != doc_key.crate_name
                {
                    continue;
                }
                for path in changed_non_test {
                    if deps.contains(*path) && !doc_files.contains(*path) {
                        return Err(format!(
                            "modified non-test file `{path}` is read by crate `{}` ({}) which has dynamic doctests (e.g. `#[doc = include_str!(...)]`); move regression tests into a dedicated test file so negative verification can run them against base",
                            doc_key.crate_name, doc_key.manifest_rel
                        )
                        .into());
                    }
                }
            }
        }
    }
    Ok(())
}

fn apply_source_replacements(mir: &str, replacements: &[(String, String)]) -> String {
    let mut out = mir.to_owned();
    for (new_path, old_path) in replacements {
        out = out.replace(
            &format!("source_file: const \"{new_path}\""),
            &format!("source_file: const \"{old_path}\""),
        );
    }
    out
}

fn pure_moved_integration_targets(
    plan: &Plan,
    base: &TreeSnapshot,
    head: &TreeSnapshot,
) -> BTreeMap<TargetKey, (TargetKey, Vec<(String, String)>)> {
    let mut map = BTreeMap::new();
    for (old_path, new_path) in &plan.moved_test_paths {
        let base_target = base.target_src_paths.iter().find(|(k, src)| {
            k.kind.iter().any(|kind| kind == "test") && src.as_str() == old_path.as_str()
        });
        let head_target = head.target_src_paths.iter().find(|(k, src)| {
            k.kind.iter().any(|kind| kind == "test") && src.as_str() == new_path.as_str()
        });
        let (Some((base_key, _)), Some((head_key, _))) = (base_target, head_target) else {
            continue;
        };
        if base_key.manifest_rel != head_key.manifest_rel {
            continue;
        }
        let base_names: BTreeSet<&str> = base
            .tests
            .iter()
            .filter(|(k, _)| k == base_key)
            .map(|(_, n)| n.as_str())
            .collect();
        let head_names: BTreeSet<&str> = head
            .tests
            .iter()
            .filter(|(k, _)| k == head_key)
            .map(|(_, n)| n.as_str())
            .collect();
        if base_names.is_empty() || base_names != head_names {
            continue;
        }
        let base_ign: BTreeSet<&str> = base
            .ignored_tests
            .iter()
            .filter(|(k, _)| k == base_key)
            .map(|(_, n)| n.as_str())
            .collect();
        let head_ign: BTreeSet<&str> = head
            .ignored_tests
            .iter()
            .filter(|(k, _)| k == head_key)
            .map(|(_, n)| n.as_str())
            .collect();
        if base_ign != head_ign {
            continue;
        }

        let mut replacements = Vec::new();
        if let (Some(old_ws), Some(new_ws)) = (
            base.target_ws_src_paths.get(base_key),
            head.target_ws_src_paths.get(head_key),
        ) && old_ws != new_ws
        {
            replacements.push((new_ws.clone(), old_ws.clone()));
        }
        if old_path != new_path {
            replacements.push((new_path.clone(), old_path.clone()));
        }

        let base_mir: BTreeMap<&str, &str> = base
            .test_only_mir
            .iter()
            .filter(|((k, _), _)| k == base_key)
            .map(|((_, s), v)| (s.as_str(), v.as_str()))
            .collect();
        let head_mir: BTreeMap<&str, String> = head
            .test_only_mir
            .iter()
            .filter(|((k, _), _)| k == head_key)
            .map(|((_, s), v)| (s.as_str(), apply_source_replacements(v, &replacements)))
            .collect();
        let matches = base_mir.len() == head_mir.len()
            && base_mir
                .iter()
                .all(|(k, v)| head_mir.get(*k).map(String::as_str) == Some(*v));
        if matches {
            map.insert(head_key.clone(), (base_key.clone(), replacements));
        }
    }
    map
}
