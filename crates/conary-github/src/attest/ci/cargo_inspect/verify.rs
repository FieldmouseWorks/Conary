//! Snapshot invariant verification across `base_tree`, `negative`, and
//! `head_tree`.
use std::collections::{BTreeMap, BTreeSet};

use super::super::{Plan, Result};
use super::parse::rs_doc_surface_unchanged;
use super::{CargoVerification, TargetKey, TreeSnapshot};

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
    //    `build.rs`, intermediate symlink, or dual target) cannot be treated as
    //    test-only.
    for path in &changed_test {
        if base.is_prod_input(path) || head.is_prod_input(path) {
            return Err(format!(
                "changed test path `{path}` is also compiled or read as a production input (including `include!`/`include_str!`/`build.rs` or dual target); separate test fixtures from production inputs so the negative tree does not mutate production code"
            )
            .into());
        }
    }

    let base_active_tests = base.active_test_multiset();
    let head_active_tests = head.active_test_multiset();
    let neg_active_tests = negative
        .map(TreeSnapshot::active_test_multiset)
        .unwrap_or_default();

    // Pure test-only revision (no non-test paths changed, and none of the
    // changed test paths are production inputs): no negative run is needed,
    // though callers still run the head positive control.
    if changed_non_test.is_empty() {
        return Ok(CargoVerification {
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
            .map(|(old_key, _, _)| old_key.clone())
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
    //    changes: newly added tests cannot be permanently ignored while
    //    attesting `unrun: []`.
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
        .map(|((c, f, item), _)| format!("{c}: {f} - {item}"))
        .collect();
    if !added_ignored_docs.is_empty() {
        return Err(format!(
            "head introduces newly ignored doctest(s) ({}) alongside non-test changes",
            added_ignored_docs.join(", ")
        )
        .into());
    }

    // 3. No added or newly-activated tests/doctests/custom-harnesses may escape
    //    negative verification, and no added or modified negative test may
    //    disappear or become `#[ignore]` on head (target-qualified!).
    let added_tests: Vec<&(TargetKey, String)> = head_all_set.difference(&base.tests).collect();
    let newly_active_tests: Vec<&(TargetKey, String)> =
        head_active_set.difference(&base_active_set).collect();
    let added_doctests: Vec<(&(String, String, String), usize)> = head_active_docs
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
                    .map(|((c, f, item), _)| format!("{c}: {f} - {item}"))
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

            // Target-qualified check: any target whose tests were added OR
            // modified on `negative` relative to `base` must keep its active
            // tests active (neither dropped via `autotests=false`/`#[cfg]` nor
            // `#[ignore]`d) on `head`.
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

            // Check whether any `harness = false` target actually changed.
            for (t, deps) in &neg.harness_false {
                if !base.harness_false.contains_key(t)
                    || deps.iter().any(|d| changed_test.contains(d.as_str()))
                {
                    has_changed_harness_false = true;
                }
            }

            let missing_doctests: Vec<String> = added_doctests
                .iter()
                .filter(|(k, hc)| neg_active_docs.get(*k).copied().unwrap_or(0) < *hc)
                .take(5)
                .map(|((c, f, item), _)| format!("{c}: {f} - {item}"))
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

    // 6. Reject modifications to non-test files containing doctests unless the
    //    file is `.rs`, the doctest inventory is unchanged, and every doc
    //    comment / `doc` / `cfg` / macro line in the file is byte-for-byte
    //    identical between `base` and `head` (allowing ordinary production
    //    edits beneath untouched doctests like `doconly`).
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

    // 7. Compare `head.test_only_mir` against `negative` (for mixed plans) or
    //    `base` (for `none` plans), mapping pure integration-test moves cleanly.
    let baseline = negative.unwrap_or(base);
    for ((target, sym), head_mir) in &head.test_only_mir {
        let mapped = (map_head_key(target), sym.clone());
        let comparable_head_mir = match moved_target_map.get(target) {
            Some((_, old_path, new_path)) => head_mir.replace(
                &format!("source_file: const \"{new_path}\""),
                &format!("source_file: const \"{old_path}\""),
            ),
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

fn pure_moved_integration_targets(
    plan: &Plan,
    base: &TreeSnapshot,
    head: &TreeSnapshot,
) -> BTreeMap<TargetKey, (TargetKey, String, String)> {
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
        let old_src_field = format!("source_file: const \"{old_path}\"");
        let new_src_field = format!("source_file: const \"{new_path}\"");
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
            .map(|((_, s), v)| (s.as_str(), v.replace(&new_src_field, &old_src_field)))
            .collect();
        let matches = base_mir.len() == head_mir.len()
            && base_mir
                .iter()
                .all(|(k, v)| head_mir.get(*k).map(String::as_str) == Some(*v));
        if matches {
            map.insert(
                head_key.clone(),
                (base_key.clone(), old_path.clone(), new_path.clone()),
            );
        }
    }
    map
}
