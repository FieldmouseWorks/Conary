//! Compiler-backed Cargo/Rust negative-run verification.
//!
//! Instead of statically emulating `rustc` and `cargo` over Rust syntax, macros,
//! includes, doctests, and `Cargo.toml` target discovery, this module queries
//! the real toolchain (`cargo metadata`, `cargo check --message-format=json`,
//! `cargo test --no-run --message-format=json -v`, `rustc --emit=mir` via
//! `RUSTC_WORKSPACE_WRAPPER`, test binary `--list` / `--list --ignored`, and
//! `cargo test --doc -- --list`) on exact git-tree checkouts materialized
//! directly from git objects (bypassing `.gitattributes` `export-ignore` and
//! smudge filters).
//!
//! Callers run `inspect_tree(repo, &plan.base_tree)` and old-code runtime
//! controls BEFORE compiling or executing any candidate tree (`negative` or
//! `head_tree`).
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

mod parse;
mod tree;

use self::parse::{
    artifact_dep_files, artifact_mir_file, artifact_target_key, canonicalize_to_rel,
    collect_build_script_inputs, extra_filename_suffix, is_harness_plumbing,
    list_libtest_executable, parse_dep_info, parse_libtest_extra_filenames, parse_mir_blocks,
    strip_doctest_line_number,
};
pub use self::parse::{doctest_display_key, normalize_slash_path};
use self::tree::{materialize_tree, write_mir_wrapper};
use super::{Plan, Result, git, oid};

/// Summary returned after compiler-backed verification succeeds, used by
/// `cn attest judge-negative` to cross-check live test execution identities
/// and coverage on `negative` and `head_tree`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CargoVerification {
    /// Expected multiset of active (non-ignored) test names on `head_tree`
    /// (unit/integration/bin/example tests + active doctests).
    pub head_active_tests: BTreeMap<String, usize>,
    /// Expected multiset of newly added/activated active test names
    /// (`head_active \ base_active`) that must execute during `negative`.
    pub added_active_tests: BTreeMap<String, usize>,
    /// Whether `head_tree` contains any `harness = false` test target.
    pub head_has_harness_false: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct TargetKey {
    manifest_rel: String,
    kind: Vec<String>,
    name: String,
}

/// Compiler-observed inventory of one git tree across all Cargo workspaces.
#[derive(Default)]
pub struct TreeSnapshot {
    /// Exact repo-relative files read by `profile.test == false` builds and
    /// `build.rs` `rerun-if-changed` directives (both lexical and canonical).
    prod_inputs: BTreeSet<String>,
    /// Repo-relative directories declared via `build.rs` `rerun-if-changed`
    /// (`""` represents the repository root `.`).
    prod_input_dirs: BTreeSet<String>,
    /// Exact repo-relative files read by `profile.test == true` builds.
    test_inputs: BTreeSet<String>,
    /// Every test reported by libtest (`harness = true`) executables (`--list`).
    tests: BTreeSet<(TargetKey, String)>,
    /// Subset of `tests` marked `#[ignore]` (`--list --ignored`).
    ignored_tests: BTreeSet<(TargetKey, String)>,
    /// Multiset of all doctests `(crate_name, canonical_file, item_without_line)`.
    doctests: BTreeMap<(String, String, String), usize>,
    /// Multiset of ignored doctests (`--doc -- --list --ignored`).
    ignored_doctests: BTreeMap<(String, String, String), usize>,
    /// Repo-relative files containing at least one doctest (including
    /// `#[doc = include_str!(...)]` targets).
    doctest_files: BTreeSet<String>,
    /// Every `harness = false` test target mapped to its exact `.d` dep-info inputs.
    harness_false: BTreeMap<TargetKey, BTreeSet<String>>,
    /// Normalized MIR blocks from `profile.test == false` builds per target.
    prod_mir: BTreeMap<(TargetKey, String), String>,
    /// Normalized MIR blocks present only in `profile.test == true` (or differing
    /// from `profile.test == false`) for each target, excluding compiler-generated
    /// test-harness entry plumbing.
    test_only_mir: BTreeMap<(TargetKey, String), String>,
}

/// Return true if `tree` contains any `Cargo.toml` manifest.
pub fn has_cargo_manifests(repo: &Path, tree: &str) -> Result<bool> {
    oid(tree)?;
    let ls = git(repo, &["ls-tree", "-r", "-z", "--name-only", tree])?;
    Ok(ls
        .split('\0')
        .any(|p| p == "Cargo.toml" || p.ends_with("/Cargo.toml")))
}

/// Convenience helper that inspects `base_tree`, `plan.tree` (when present),
/// and `head_tree` in order and validates all invariants via [`verify_snapshots`].
pub fn verify_plan(repo: &Path, plan: &Plan) -> Result<CargoVerification> {
    oid(&plan.base_tree)?;
    oid(&plan.head_tree)?;
    if let Some(neg) = &plan.tree {
        oid(neg)?;
    }
    if plan.non_test_paths.is_empty() && plan.test_paths.is_empty() {
        return Ok(CargoVerification {
            head_active_tests: BTreeMap::new(),
            added_active_tests: BTreeMap::new(),
            head_has_harness_false: false,
        });
    }
    let base = inspect_tree(repo, &plan.base_tree)?;
    let negative = match &plan.tree {
        Some(neg) => Some(inspect_tree(repo, neg)?),
        None => None,
    };
    let head = inspect_tree(repo, &plan.head_tree)?;
    verify_snapshots(plan, &base, negative.as_ref(), &head)
}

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
    //    `build.rs`, symlinked prod input, or dual target) cannot be treated as
    //    test-only.
    for path in &changed_test {
        if base.is_prod_input(path) || head.is_prod_input(path) {
            return Err(format!(
                "changed test path `{path}` is also compiled or read as a production input (including `include!`/`include_str!`/`build.rs` or dual target); separate test fixtures from production inputs so the negative tree does not mutate production code"
            )
            .into());
        }
    }

    let head_active_tests = head.active_test_multiset();
    let base_active_tests = base.active_test_multiset();

    // Pure test-only revision (no non-test paths changed, and none of the
    // changed test paths are production inputs): no negative run is needed,
    // though callers still run the head positive control.
    if changed_non_test.is_empty() {
        return Ok(CargoVerification {
            head_active_tests,
            added_active_tests: BTreeMap::new(),
            head_has_harness_false: !head.harness_false.is_empty(),
        });
    }

    let base_active_set = base.active_libtest_set();
    let head_active_set = head.active_libtest_set();
    let head_active_docs = head.active_doctest_counts();
    let base_active_docs = base.active_doctest_counts();

    // 2. No added or newly-activated tests/doctests/custom-harnesses may escape
    //    negative verification, and no newly-added negative test may disappear
    //    or become `#[ignore]` on head.
    let added_tests: Vec<&(TargetKey, String)> = head.tests.difference(&base.tests).collect();
    let newly_active_tests: Vec<&(TargetKey, String)> = head_active_set
        .difference(&base_active_set)
        .copied()
        .collect();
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
            let neg_active_set = neg.active_libtest_set();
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
            // Any test newly active on `negative` (not active on `base`) MUST
            // also remain active (neither dropped nor ignored) on `head`.
            let dropped_or_ignored_on_head: Vec<String> = neg_active_set
                .difference(&base_active_set)
                .filter(|t| !head_active_set.contains(*t))
                .take(5)
                .map(|(t, n)| format!("{}::{}", t.name, n))
                .collect();
            if !dropped_or_ignored_on_head.is_empty() {
                return Err(format!(
                    "negative test(s) ({}) are dropped or `#[ignore]`d on head; a regression test must execute and pass on head",
                    dropped_or_ignored_on_head.join(", ")
                )
                .into());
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

    // 3. Modified test-only source/fixture files outside dedicated test paths
    //    (e.g. `#[cfg(test)] mod checks;` -> `src/checks.rs`, `src/expected.txt`
    //    read by `include_str!` in a test, or `checks/cases.rs` loaded by a
    //    test target) must never silently stay stale or skip negative runs.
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

    // 4. Modified inputs of any `harness = false` test target (`[[test]]` or
    //    `[[bin]] test = true, harness = false`) outside dedicated test paths
    //    cannot be verified by libtest `--list` or isolated in `negative`.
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

    // 5. Reject modifications to any non-test file containing doctests
    //    (including `#[doc = include_str!(...)]` targets) on BOTH `none` and
    //    mixed plans: `negative` retains `base`'s version of non-test files,
    //    so modified doctests in non-test files never run on `negative`.
    for path in &changed_non_test {
        if base.doctest_files.contains(*path) || head.doctest_files.contains(*path) {
            return Err(format!(
                "modified non-test file `{path}` contains Rust doctests; move regression tests into a dedicated test file so negative verification can run them against base"
            )
            .into());
        }
    }

    // 6. Compare `head.test_only_mir` against `negative` (for mixed plans,
    //    where dedicated test files already match `head`) or `base` (for `none`
    //    plans). Any surviving test-only item that changed, or any `#[cfg(test)]`
    //    helper promoted to production with a different body, means a non-test
    //    file altered test code that `negative` does not carry.
    let baseline = negative.unwrap_or(base);
    for (key, head_mir) in &head.test_only_mir {
        match baseline.test_only_mir.get(key) {
            Some(base_mir) if base_mir == head_mir => {}
            _ => {
                return Err(format!(
                    "modified non-test code altered test-only Rust item `{}` in target `{}` ({}); move tests and `#[cfg(test)]` helpers into dedicated test files (`tests/`, `**/tests.rs`, `**/tests/**`)",
                    key.1, key.0.name, key.0.manifest_rel
                )
                .into());
            }
        }
    }
    for (key, base_mir) in &baseline.test_only_mir {
        if !head.test_only_mir.contains_key(key)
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

    // Compute exact multiset of newly added/activated active test names that
    // must actually execute during `negative`.
    let mut added_active_tests = BTreeMap::new();
    for (name, &hc) in &head_active_tests {
        let bc = base_active_tests.get(name).copied().unwrap_or(0);
        if hc > bc {
            added_active_tests.insert(name.clone(), hc - bc);
        }
    }

    Ok(CargoVerification {
        head_active_tests,
        added_active_tests,
        head_has_harness_false: !head.harness_false.is_empty(),
    })
}

impl TreeSnapshot {
    fn is_prod_input(&self, rel: &str) -> bool {
        if self.prod_inputs.contains(rel) {
            return true;
        }
        self.prod_input_dirs
            .iter()
            .any(|dir| dir.is_empty() || rel == dir || rel.starts_with(&format!("{dir}/")))
    }

    fn active_libtest_set(&self) -> BTreeSet<&(TargetKey, String)> {
        self.tests
            .iter()
            .filter(|t| !self.ignored_tests.contains(*t))
            .collect()
    }

    fn active_doctest_counts(&self) -> BTreeMap<(String, String, String), usize> {
        let mut out = BTreeMap::new();
        for (k, &total) in &self.doctests {
            let ign = self.ignored_doctests.get(k).copied().unwrap_or(0);
            let active = total.saturating_sub(ign);
            if active > 0 {
                out.insert(k.clone(), active);
            }
        }
        out
    }

    fn active_test_multiset(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for (_, name) in self.active_libtest_set() {
            *counts.entry(name.clone()).or_insert(0) += 1;
        }
        for ((_, file, item), active) in self.active_doctest_counts() {
            let key = doctest_display_key(&file, &item);
            *counts.entry(key).or_insert(0) += active;
        }
        counts
    }
}

/// Materialize `tree` directly from git objects (bypassing `.gitattributes`
/// `export-ignore` and filters) and inspect all Cargo workspaces in it.
pub fn inspect_tree(repo: &Path, tree: &str) -> Result<TreeSnapshot> {
    oid(tree)?;
    let work = tempfile::tempdir()?;
    let src_dir = work.path().join("src");
    std::fs::create_dir_all(&src_dir)?;
    materialize_tree(repo, tree, &src_dir)?;
    let canonical_root = std::fs::canonicalize(&src_dir)?;
    let mir_wrapper = write_mir_wrapper(work.path())?;

    let workspace_roots = discover_workspace_roots(repo, tree, &canonical_root)?;
    let mut snap = TreeSnapshot::default();

    for (idx, ws_root) in workspace_roots.iter().enumerate() {
        let locked = ws_root.join("Cargo.lock").is_file();
        let meta = cargo_metadata(ws_root)?;
        let pkg_dirs = package_dirs_by_id(&meta);
        let target_kinds = workspace_target_kinds(&meta);

        // Pass 1: production-only check (`profile.test == false`) with `--emit=mir`
        // via `RUSTC_WORKSPACE_WRAPPER` so `.cargo/config.toml` rustflags stay intact.
        let check_target = work.path().join(format!("target-check-{idx}"));
        let prod_mir = run_cargo_check(
            ws_root,
            &canonical_root,
            &check_target,
            &mir_wrapper,
            locked,
            &pkg_dirs,
            &target_kinds,
            &mut snap,
        )?;

        // Pass 2: `cargo test --no-run --message-format=json -v` with `--emit=mir`
        // in its own fresh target directory so every target compiles fresh and
        // prints its exact `rustc` flags (`--test` vs `--cfg test`).
        let test_target = work.path().join(format!("target-test-{idx}"));
        run_cargo_test_inspect(
            ws_root,
            &canonical_root,
            &test_target,
            &mir_wrapper,
            locked,
            &pkg_dirs,
            &prod_mir,
            &mut snap,
        )?;

        // Pass 3: `cargo test --workspace --doc -- --list` (and `--ignored`)
        // only when at least one workspace package has a doctest-enabled target.
        if target_kinds.has_doctests {
            run_cargo_doctest_list(
                ws_root,
                &canonical_root,
                &test_target,
                locked,
                &pkg_dirs,
                false,
                &mut snap,
            )?;
            run_cargo_doctest_list(
                ws_root,
                &canonical_root,
                &test_target,
                locked,
                &pkg_dirs,
                true,
                &mut snap,
            )?;
        }
    }

    Ok(snap)
}

fn cargo_cmd(ws_root: &Path, target_dir: Option<&Path>, mir_wrapper: Option<&Path>) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(ws_root)
        .env("CARGO_TERM_COLOR", "never")
        .env_remove("GITHUB_OUTPUT")
        .env_remove("GITHUB_ENV")
        .env_remove("GITHUB_PATH")
        .env_remove("GITHUB_STEP_SUMMARY");
    if let Some(t) = target_dir {
        cmd.env("CARGO_TARGET_DIR", t);
    }
    if let Some(wrapper) = mir_wrapper {
        match std::env::var("RUSTC_WORKSPACE_WRAPPER") {
            Ok(prev) if !prev.is_empty() => {
                cmd.env("CONARY_PREV_WORKSPACE_WRAPPER", prev);
            }
            _ => {
                cmd.env_remove("CONARY_PREV_WORKSPACE_WRAPPER");
            }
        }
        cmd.env("RUSTC_WORKSPACE_WRAPPER", wrapper);
    }
    cmd
}

#[derive(Default)]
struct TargetKinds {
    has_lib: bool,
    has_bins: bool,
    has_examples: bool,
    has_doctests: bool,
}

fn workspace_target_kinds(meta: &serde_json::Value) -> TargetKinds {
    let mut kinds = TargetKinds::default();
    if let Some(pkgs) = meta.get("packages").and_then(|v| v.as_array()) {
        for pkg in pkgs {
            if let Some(targets) = pkg.get("targets").and_then(|v| v.as_array()) {
                for tgt in targets {
                    let is_doctest = tgt
                        .get("doctest")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if let Some(arr) = tgt.get("kind").and_then(|v| v.as_array()) {
                        for k in arr.iter().filter_map(|v| v.as_str()) {
                            match k {
                                "lib" | "rlib" | "dylib" | "cdylib" | "staticlib"
                                | "proc-macro" => {
                                    kinds.has_lib = true;
                                    if is_doctest {
                                        kinds.has_doctests = true;
                                    }
                                }
                                "bin" => kinds.has_bins = true,
                                "example" => kinds.has_examples = true,
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }
    kinds
}

fn discover_workspace_roots(
    repo: &Path,
    tree: &str,
    canonical_root: &Path,
) -> Result<Vec<PathBuf>> {
    let ls = git(repo, &["ls-tree", "-r", "-z", "--name-only", tree])?;
    let all_manifests: Vec<&str> = ls
        .split('\0')
        .filter(|p| *p == "Cargo.toml" || p.ends_with("/Cargo.toml"))
        .collect();
    if all_manifests.is_empty() {
        return Ok(vec![]);
    }
    let non_test_manifests: Vec<&str> = all_manifests
        .iter()
        .copied()
        .filter(|p| !p.starts_with("tests/") && !p.contains("/tests/"))
        .collect();
    let manifests = if non_test_manifests.is_empty() {
        all_manifests
    } else {
        non_test_manifests
    };

    let mut roots = BTreeSet::new();
    for rel in manifests {
        let abs = canonical_root.join(rel);
        if !abs.is_file() {
            continue;
        }
        let out = cargo_cmd(canonical_root, None, None)
            .args([
                "metadata",
                "--no-deps",
                "--format-version",
                "1",
                "--manifest-path",
            ])
            .arg(&abs)
            .output()?;
        if !out.status.success() {
            return Err(format!(
                "cargo metadata failed for `{rel}` on tree {tree}: {}",
                String::from_utf8_lossy(&out.stderr)
            )
            .into());
        }
        let meta: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        if let Some(ws) = meta.get("workspace_root").and_then(|v| v.as_str()) {
            let canon = std::fs::canonicalize(ws)?;
            if canon.starts_with(canonical_root) {
                roots.insert(canon);
            }
        }
    }
    Ok(roots.into_iter().collect())
}

fn cargo_metadata(ws_root: &Path) -> Result<serde_json::Value> {
    let out = cargo_cmd(ws_root, None, None)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "cargo metadata failed in {}: {}",
            ws_root.display(),
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn package_dirs_by_id(meta: &serde_json::Value) -> BTreeMap<String, PathBuf> {
    let mut map = BTreeMap::new();
    if let Some(pkgs) = meta.get("packages").and_then(|v| v.as_array()) {
        for pkg in pkgs {
            if let (Some(id), Some(manifest)) = (
                pkg.get("id").and_then(|v| v.as_str()),
                pkg.get("manifest_path").and_then(|v| v.as_str()),
            ) && let Some(parent) = Path::new(manifest).parent()
            {
                map.insert(id.to_owned(), parent.to_path_buf());
            }
        }
    }
    map
}

#[allow(clippy::too_many_arguments)]
fn run_cargo_check(
    ws_root: &Path,
    canonical_root: &Path,
    target_dir: &Path,
    mir_wrapper: &Path,
    locked: bool,
    pkg_dirs: &BTreeMap<String, PathBuf>,
    target_kinds: &TargetKinds,
    snap: &mut TreeSnapshot,
) -> Result<BTreeMap<TargetKey, BTreeMap<String, String>>> {
    if !target_kinds.has_lib && !target_kinds.has_bins && !target_kinds.has_examples {
        return Ok(BTreeMap::new());
    }
    let mut cmd = cargo_cmd(ws_root, Some(target_dir), Some(mir_wrapper));
    cmd.args(["check", "--workspace", "--message-format=json"]);
    if target_kinds.has_lib {
        cmd.arg("--lib");
    }
    if target_kinds.has_bins {
        cmd.arg("--bins");
    }
    if target_kinds.has_examples {
        cmd.arg("--examples");
    }
    if locked {
        cmd.arg("--locked");
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(format!(
            "cargo check failed while inspecting Cargo inputs: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }

    let mut prod_mir: BTreeMap<TargetKey, BTreeMap<String, String>> = BTreeMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match msg.get("reason").and_then(|v| v.as_str()) {
            Some("build-script-executed") => {
                collect_build_script_inputs(&msg, pkg_dirs, canonical_root, snap);
            }
            Some("compiler-artifact") => {
                let is_test = msg
                    .pointer("/profile/test")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if is_test {
                    continue;
                }
                let Some(key) = artifact_target_key(&msg, canonical_root) else {
                    continue;
                };
                for dep_path in artifact_dep_files(&msg) {
                    for rel in parse_dep_info(&dep_path, ws_root, canonical_root) {
                        snap.prod_inputs.insert(rel);
                    }
                }
                if let Some(mir_path) = artifact_mir_file(&msg)
                    && let Ok(txt) = std::fs::read_to_string(&mir_path)
                {
                    let blocks = parse_mir_blocks(&txt);
                    for (sym, body) in &blocks {
                        snap.prod_mir
                            .insert((key.clone(), sym.clone()), body.clone());
                    }
                    prod_mir.insert(key, blocks);
                }
            }
            _ => {}
        }
    }
    Ok(prod_mir)
}

#[allow(clippy::too_many_arguments)]
fn run_cargo_test_inspect(
    ws_root: &Path,
    canonical_root: &Path,
    target_dir: &Path,
    mir_wrapper: &Path,
    locked: bool,
    pkg_dirs: &BTreeMap<String, PathBuf>,
    prod_mir: &BTreeMap<TargetKey, BTreeMap<String, String>>,
    snap: &mut TreeSnapshot,
) -> Result<()> {
    let mut cmd = cargo_cmd(ws_root, Some(target_dir), Some(mir_wrapper));
    cmd.args([
        "test",
        "--workspace",
        "--no-run",
        "--message-format=json",
        "-v",
    ]);
    if locked {
        cmd.arg("--locked");
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(format!(
            "cargo test --no-run failed while inspecting Rust tests: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }

    let stderr = String::from_utf8_lossy(&out.stderr);
    let libtest_suffixes = parse_libtest_extra_filenames(&stderr);

    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match msg.get("reason").and_then(|v| v.as_str()) {
            Some("build-script-executed") => {
                collect_build_script_inputs(&msg, pkg_dirs, canonical_root, snap);
            }
            Some("compiler-artifact") => {
                let is_test = msg
                    .pointer("/profile/test")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let Some(key) = artifact_target_key(&msg, canonical_root) else {
                    continue;
                };
                let mut deps = BTreeSet::new();
                for dep_path in artifact_dep_files(&msg) {
                    deps.extend(parse_dep_info(&dep_path, ws_root, canonical_root));
                }
                if !is_test {
                    snap.prod_inputs.extend(deps);
                    continue;
                }
                snap.test_inputs.extend(deps.iter().cloned());

                let Some(exe) = msg.get("executable").and_then(|v| v.as_str()) else {
                    continue;
                };
                let suffix = extra_filename_suffix(Path::new(exe));
                let is_libtest = suffix
                    .as_deref()
                    .is_some_and(|s| libtest_suffixes.contains(s));
                if !is_libtest {
                    snap.harness_false.insert(key, deps);
                    continue;
                }

                let pkg_dir = msg
                    .get("package_id")
                    .and_then(|v| v.as_str())
                    .and_then(|id| pkg_dirs.get(id))
                    .map(PathBuf::as_path)
                    .unwrap_or(ws_root);
                let listed = list_libtest_executable(Path::new(exe), pkg_dir, false)?;
                for name in listed {
                    snap.tests.insert((key.clone(), name));
                }
                let ignored = list_libtest_executable(Path::new(exe), pkg_dir, true)?;
                for name in ignored {
                    snap.ignored_tests.insert((key.clone(), name));
                }

                if let Some(mir_path) = artifact_mir_file(&msg)
                    && let Ok(txt) = std::fs::read_to_string(&mir_path)
                {
                    let test_blocks = parse_mir_blocks(&txt);
                    let prod_blocks = prod_mir.get(&key);
                    for (sym, body) in test_blocks {
                        if is_harness_plumbing(&sym) {
                            continue;
                        }
                        let unchanged_in_prod =
                            prod_blocks.and_then(|p| p.get(&sym)) == Some(&body);
                        if !unchanged_in_prod {
                            snap.test_only_mir.insert((key.clone(), sym), body);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn run_cargo_doctest_list(
    ws_root: &Path,
    canonical_root: &Path,
    target_dir: &Path,
    locked: bool,
    pkg_dirs: &BTreeMap<String, PathBuf>,
    ignored_only: bool,
    snap: &mut TreeSnapshot,
) -> Result<()> {
    let mut cmd = cargo_cmd(ws_root, Some(target_dir), None);
    cmd.args(["test", "--workspace", "--doc"]);
    if locked {
        cmd.arg("--locked");
    }
    cmd.args(["--", "--list"]);
    if ignored_only {
        cmd.arg("--ignored");
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(format!(
            "cargo test --doc -- --list failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }

    let mut current_crate = String::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Doc-tests ") {
            current_crate = rest.trim().to_owned();
            continue;
        }
        let Some(entry) = trimmed.strip_suffix(": test") else {
            continue;
        };
        let Some((raw_file, rest)) = entry.split_once(" - ") else {
            continue;
        };
        let item = strip_doctest_line_number(rest);
        let raw_trimmed = raw_file.trim();
        let rel_file = canonicalize_to_rel(raw_trimmed, ws_root, canonical_root)
            .or_else(|| {
                pkg_dirs
                    .values()
                    .find_map(|dir| canonicalize_to_rel(raw_trimmed, dir, canonical_root))
            })
            .unwrap_or_else(|| normalize_slash_path(raw_trimmed));
        if !ignored_only {
            snap.doctest_files.insert(rel_file.clone());
            *snap
                .doctests
                .entry((current_crate.clone(), rel_file, item))
                .or_insert(0) += 1;
        } else {
            *snap
                .ignored_doctests
                .entry((current_crate.clone(), rel_file, item))
                .or_insert(0) += 1;
        }
    }
    Ok(())
}
