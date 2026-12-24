//! Compiler-backed Cargo/Rust negative-run verification.
//!
//! Queries the real toolchain (`cargo metadata`, `cargo build`, `cargo test
//! --no-run -v`, `rustc --emit=mir` via `RUSTC_WORKSPACE_WRAPPER`, test binary
//! `--list` / `--list --ignored`, and `cargo test --doc -- --list`) on exact
//! git-tree checkouts materialized directly from git objects.
//!
//! Callers run `inspect_tree_with_args(repo, &plan.base_tree, ...)` and
//! old-code runtime controls BEFORE compiling or executing any candidate tree.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

mod doc_surface;
mod parse;
mod tree;
mod verify;

use self::parse::{
    artifact_dep_files, artifact_mir_file, artifact_src_rel, artifact_target_key,
    canonicalize_to_rel, collect_build_script_inputs, extra_filename_suffix, is_harness_plumbing,
    list_libtest_executable, parse_dep_info, parse_libtest_extra_filenames, parse_mir_blocks,
    record_path_and_symlink_prefixes, strip_doctest_line_number,
};
pub use self::parse::{doctest_display_key, normalize_slash_path};
pub use self::tree::{
    ConfigRecorder, RecordedBinary, RecordedRun, read_config_and_binaries, read_config_log,
    read_run_records,
};
use self::tree::{materialize_tree, write_rustc_wrapper};
pub use self::verify::verify_snapshots;
use super::{Plan, Result, git, oid, repo_root};

/// Unique compiler-observed Cargo target identity.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TargetKey {
    pub manifest_rel: String,
    pub kind: Vec<String>,
    pub name: String,
}

/// Per-target runtime test expectation used by `cn attest judge-negative` to
/// enforce target-qualified execution coverage and failure attribution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetExpectation {
    pub crate_name: String,
    pub src_rel: String,
    pub ws_src_rel: String,
    pub is_harness_false: bool,
    pub active_tests: BTreeSet<String>,
    pub ignored_tests: BTreeSet<String>,
}

/// Summary returned after compiler-backed verification succeeds, used by
/// `cn attest judge-negative` to cross-check live test execution identities,
/// compile configurations, and coverage on `base_tree`, `negative`, and
/// `head_tree`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CargoVerification {
    /// Expected per-target test inventories on `base_tree`.
    pub base_targets: BTreeMap<TargetKey, TargetExpectation>,
    /// Expected per-target test inventories on `negative` (empty when `None`).
    pub neg_targets: BTreeMap<TargetKey, TargetExpectation>,
    /// Expected per-target test inventories on `head_tree`.
    pub head_targets: BTreeMap<TargetKey, TargetExpectation>,
    /// Expected active doctests per crate on `base_tree`: `crate -> (display_key -> count)`.
    pub base_active_doctests: BTreeMap<String, BTreeMap<String, usize>>,
    /// Expected active doctests per crate on `negative`.
    pub neg_active_doctests: BTreeMap<String, BTreeMap<String, usize>>,
    /// Expected active doctests per crate on `head_tree`.
    pub head_active_doctests: BTreeMap<String, BTreeMap<String, usize>>,
    /// Expected ignored doctest counts per crate on `base_tree`.
    pub base_ignored_doctests: BTreeMap<String, usize>,
    /// Expected ignored doctest counts per crate on `negative`.
    pub neg_ignored_doctests: BTreeMap<String, usize>,
    /// Expected ignored doctest counts per crate on `head_tree`.
    pub head_ignored_doctests: BTreeMap<String, usize>,
    /// Expected multiset of active (non-ignored) test names on `base_tree`.
    pub base_active_tests: BTreeMap<String, usize>,
    /// Expected multiset of active (non-ignored) test names on `head_tree`.
    pub head_active_tests: BTreeMap<String, usize>,
    /// Expected multiset of active (non-ignored) test names on `negative`
    /// (empty when `plan.tree` is `None`).
    pub neg_active_tests: BTreeMap<String, usize>,
    /// Whether any `harness = false` test target was added or modified in this
    /// revision (never true solely because an unrelated custom harness exists).
    pub has_changed_harness_false: bool,
    /// Workspace `rustc` config signatures logged during `base_tree` test build.
    pub base_compile_configs: BTreeSet<String>,
    /// Workspace `rustc` config signatures logged during `negative` test build.
    pub neg_compile_configs: BTreeSet<String>,
    /// Workspace `rustc` config signatures logged during `head_tree` test build.
    pub head_compile_configs: BTreeSet<String>,
}

/// Compiler-observed inventory of one git tree across all Cargo workspaces.
#[derive(Default)]
pub struct TreeSnapshot {
    /// Exact repo-relative files read by `profile.test == false` builds,
    /// compiled production package manifests, and `build.rs` `rerun-if-changed`
    /// directives (lexical, symlink prefixes, and canonical).
    prod_inputs: BTreeSet<String>,
    /// Repo-relative directories declared via `build.rs` `rerun-if-changed`
    /// (`""` represents the repository root `.`).
    prod_input_dirs: BTreeSet<String>,
    /// Per-target production `.d` dep-info inputs (used to detect external
    /// doctest inputs like `#[doc = include_str!("../sample.md")]`).
    target_prod_inputs: BTreeMap<TargetKey, BTreeSet<String>>,
    /// Normalized `build-script-executed` outputs (env, cfgs, link directives,
    /// generated `OUT_DIR` file hashes) per in-repo package directory.
    build_script_outputs: BTreeMap<String, String>,
    /// Exact repo-relative files read by `profile.test == true` builds.
    test_inputs: BTreeSet<String>,
    /// Repo-relative `src_path` for each inspected test target.
    target_src_paths: BTreeMap<TargetKey, String>,
    /// Workspace-relative `src_path` for each inspected test target (matches
    /// `rustc` `source_file` strings and `--run` binary source paths).
    target_ws_src_paths: BTreeMap<TargetKey, String>,
    /// Every test reported by libtest (`harness = true`) executables (`--list`).
    tests: BTreeSet<(TargetKey, String)>,
    /// Subset of `tests` marked `#[ignore]` (`--list --ignored`).
    ignored_tests: BTreeSet<(TargetKey, String)>,
    /// Multiset of all doctests `(crate_name, ws_rel_file, item_without_line)`.
    doctests: BTreeMap<(String, String, String), usize>,
    /// Multiset of ignored doctests (`--doc -- --list --ignored`).
    ignored_doctests: BTreeMap<(String, String, String), usize>,
    /// Repo-relative files containing at least one doctest.
    doctest_files: BTreeSet<String>,
    /// Crate names containing at least one doctest.
    doctest_crates: BTreeSet<String>,
    /// Raw file contents of `.rs` files in `doctest_files` (for doc-surface checks).
    doc_file_sources: BTreeMap<String, String>,
    /// Every `harness = false` test target mapped to its exact `.d` dep-info inputs.
    harness_false: BTreeMap<TargetKey, BTreeSet<String>>,
    /// Normalized MIR blocks for `harness = false` test targets.
    harness_false_mir: BTreeMap<TargetKey, BTreeMap<String, String>>,
    /// Normalized MIR blocks from `profile.test == false` builds per target.
    prod_mir: BTreeMap<(TargetKey, String), String>,
    /// Normalized MIR blocks present only in `profile.test == true` (or differing
    /// from `profile.test == false`) for each target, excluding compiler-generated
    /// test-harness entry plumbing.
    test_only_mir: BTreeMap<(TargetKey, String), String>,
    /// Workspace `rustc` configuration signatures logged during `cargo test --no-run`.
    test_compile_configs: BTreeSet<String>,
}

/// Return true if `tree` contains any `Cargo.toml` manifest.
pub fn has_cargo_manifests(repo: &Path, tree: &str) -> Result<bool> {
    let root = repo_root(repo)?;
    oid(tree)?;
    let ls = git(&root, &["ls-tree", "-r", "-z", "--name-only", tree])?;
    Ok(ls
        .split('\0')
        .any(|p| p == "Cargo.toml" || p.ends_with("/Cargo.toml")))
}

/// Convenience helper that inspects `base_tree`, `plan.tree` (when present),
/// and `head_tree` in order and validates all invariants via [`verify_snapshots`].
pub fn verify_plan(repo: &Path, plan: &Plan) -> Result<CargoVerification> {
    let root = repo_root(repo)?;
    oid(&plan.base_tree)?;
    oid(&plan.head_tree)?;
    if let Some(neg) = &plan.tree {
        oid(neg)?;
    }
    if plan.non_test_paths.is_empty() && plan.test_paths.is_empty() {
        return Ok(CargoVerification {
            base_targets: BTreeMap::new(),
            neg_targets: BTreeMap::new(),
            head_targets: BTreeMap::new(),
            base_active_doctests: BTreeMap::new(),
            neg_active_doctests: BTreeMap::new(),
            head_active_doctests: BTreeMap::new(),
            base_ignored_doctests: BTreeMap::new(),
            neg_ignored_doctests: BTreeMap::new(),
            head_ignored_doctests: BTreeMap::new(),
            base_active_tests: BTreeMap::new(),
            head_active_tests: BTreeMap::new(),
            neg_active_tests: BTreeMap::new(),
            has_changed_harness_false: false,
            base_compile_configs: BTreeSet::new(),
            neg_compile_configs: BTreeSet::new(),
            head_compile_configs: BTreeSet::new(),
        });
    }
    let base = inspect_tree(&root, &plan.base_tree)?;
    let negative = match &plan.tree {
        Some(neg) => Some(inspect_tree(&root, neg)?),
        None => None,
    };
    let head = inspect_tree(&root, &plan.head_tree)?;
    verify_snapshots(plan, &base, negative.as_ref(), &head)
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

    fn active_doctests_by_crate(&self) -> BTreeMap<String, BTreeMap<String, usize>> {
        let mut by_crate: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
        for ((crate_name, ws_file, item), active) in self.active_doctest_counts() {
            let key = doctest_display_key(&ws_file, &item);
            *by_crate
                .entry(crate_name)
                .or_default()
                .entry(key)
                .or_insert(0) += active;
        }
        by_crate
    }

    fn ignored_doctests_by_crate(&self) -> BTreeMap<String, usize> {
        let mut by_crate: BTreeMap<String, usize> = BTreeMap::new();
        for ((crate_name, _, _), &count) in &self.ignored_doctests {
            *by_crate.entry(crate_name.clone()).or_insert(0) += count;
        }
        by_crate
    }

    fn target_expectations(&self) -> BTreeMap<TargetKey, TargetExpectation> {
        let mut out = BTreeMap::new();
        for (key, src_rel) in &self.target_src_paths {
            let ws_src_rel = self
                .target_ws_src_paths
                .get(key)
                .cloned()
                .unwrap_or_else(|| src_rel.clone());
            let is_harness_false = self.harness_false.contains_key(key);
            let active_tests: BTreeSet<String> = self
                .tests
                .iter()
                .filter(|(k, _)| k == key)
                .filter(|t| !self.ignored_tests.contains(*t))
                .map(|(_, n)| n.clone())
                .collect();
            let ignored_tests: BTreeSet<String> = self
                .ignored_tests
                .iter()
                .filter(|(k, _)| k == key)
                .map(|(_, n)| n.clone())
                .collect();
            out.insert(
                key.clone(),
                TargetExpectation {
                    crate_name: key.name.replace('-', "_"),
                    src_rel: src_rel.clone(),
                    ws_src_rel,
                    is_harness_false,
                    active_tests,
                    ignored_tests,
                },
            );
        }
        out
    }

    fn active_test_multiset(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for (_, name) in self
            .tests
            .iter()
            .filter(|t| !self.ignored_tests.contains(*t))
        {
            *counts.entry(name.clone()).or_insert(0) += 1;
        }
        for ((_, ws_file, item), active) in self.active_doctest_counts() {
            let key = doctest_display_key(&ws_file, &item);
            *counts.entry(key).or_insert(0) += active;
        }
        counts
    }
}

/// Materialize `tree` directly from git objects and inspect all Cargo
/// workspaces with default Cargo feature/profile flags.
pub fn inspect_tree(repo: &Path, tree: &str) -> Result<TreeSnapshot> {
    inspect_tree_with_args(repo, tree, &[])
}

/// Materialize `tree` directly from git objects and inspect all Cargo
/// workspaces forwarding caller-supplied `cargo_args` (e.g. `--all-features`).
pub fn inspect_tree_with_args(
    repo: &Path,
    tree: &str,
    cargo_args: &[String],
) -> Result<TreeSnapshot> {
    let root = repo_root(repo)?;
    oid(tree)?;
    let work = tempfile::tempdir()?;
    let src_dir = work.path().join("src");
    std::fs::create_dir_all(&src_dir)?;
    materialize_tree(&root, tree, &src_dir)?;
    let canonical_root = std::fs::canonicalize(&src_dir)?;
    let mir_wrapper = write_rustc_wrapper(work.path(), true)?;

    let workspace_roots = discover_workspace_roots(&root, tree, &canonical_root)?;
    let mut snap = TreeSnapshot::default();

    for (idx, ws_root) in workspace_roots.iter().enumerate() {
        let locked = ws_root.join("Cargo.lock").is_file();
        let meta = cargo_metadata(ws_root, locked)?;
        let pkg_dirs = package_dirs_by_id(&meta, &canonical_root);
        let target_kinds = workspace_target_kinds(&meta);

        let prod_target = work.path().join(format!("target-prod-{idx}"));
        let prod_mir = run_cargo_prod_build(
            ws_root,
            &canonical_root,
            &prod_target,
            &mir_wrapper,
            locked,
            cargo_args,
            &pkg_dirs,
            &target_kinds,
            &mut snap,
        )?;

        let test_target = work.path().join(format!("target-test-{idx}"));
        let cfg_log = work.path().join(format!("test-cfg-{idx}.log"));
        run_cargo_test_inspect(
            ws_root,
            &canonical_root,
            &test_target,
            &mir_wrapper,
            &cfg_log,
            locked,
            cargo_args,
            &pkg_dirs,
            &prod_mir,
            &mut snap,
        )?;
        snap.test_compile_configs.extend(read_config_log(&cfg_log));

        for (pkg_spec, crate_name) in &target_kinds.doctest_packages {
            run_cargo_doctest_list(
                ws_root,
                &canonical_root,
                &test_target,
                locked,
                cargo_args,
                &pkg_dirs,
                pkg_spec,
                crate_name,
                false,
                &mut snap,
            )?;
            run_cargo_doctest_list(
                ws_root,
                &canonical_root,
                &test_target,
                locked,
                cargo_args,
                &pkg_dirs,
                pkg_spec,
                crate_name,
                true,
                &mut snap,
            )?;
        }
    }

    for rel in &snap.doctest_files {
        if rel.ends_with(".rs")
            && let Ok(src) = std::fs::read_to_string(canonical_root.join(rel))
        {
            snap.doc_file_sources.insert(rel.clone(), src);
        }
    }

    Ok(snap)
}

fn cargo_cmd(
    ws_root: &Path,
    target_dir: Option<&Path>,
    wrapper: Option<&Path>,
    config_log: Option<&Path>,
) -> Command {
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
    if let Some(w) = wrapper {
        match std::env::var("RUSTC_WORKSPACE_WRAPPER") {
            Ok(prev) if !prev.is_empty() => {
                cmd.env("CONARY_PREV_WORKSPACE_WRAPPER", prev);
            }
            _ => {
                cmd.env_remove("CONARY_PREV_WORKSPACE_WRAPPER");
            }
        }
        cmd.env("RUSTC_WORKSPACE_WRAPPER", w);
    }
    match config_log {
        Some(log) => {
            cmd.env("CONARY_RUSTC_CONFIG_LOG", log);
        }
        None => {
            cmd.env_remove("CONARY_RUSTC_CONFIG_LOG");
        }
    }
    cmd
}

#[derive(Default)]
struct TargetKinds {
    has_lib: bool,
    has_bins: bool,
    has_examples: bool,
    /// `(pkg_spec, lib_crate_name)` for each workspace member with doctests enabled.
    doctest_packages: Vec<(String, String)>,
}

fn workspace_target_kinds(meta: &serde_json::Value) -> TargetKinds {
    let mut kinds = TargetKinds::default();
    let members: BTreeSet<&str> = meta
        .get("workspace_members")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    if let Some(pkgs) = meta.get("packages").and_then(|v| v.as_array()) {
        for pkg in pkgs {
            let id = pkg.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if !members.is_empty() && !members.contains(id) {
                continue;
            }
            let pkg_spec = match (
                pkg.get("name").and_then(|v| v.as_str()),
                pkg.get("version").and_then(|v| v.as_str()),
            ) {
                (Some(n), Some(v)) => format!("{n}@{v}"),
                _ => continue,
            };
            if let Some(targets) = pkg.get("targets").and_then(|v| v.as_array()) {
                for tgt in targets {
                    let is_doctest = tgt
                        .get("doctest")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let crate_name = tgt
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(|n| n.replace('-', "_"));
                    if let Some(arr) = tgt.get("kind").and_then(|v| v.as_array()) {
                        for k in arr.iter().filter_map(|v| v.as_str()) {
                            match k {
                                "lib" | "rlib" | "dylib" | "cdylib" | "staticlib"
                                | "proc-macro" => {
                                    kinds.has_lib = true;
                                    if is_doctest && let Some(cname) = &crate_name {
                                        let entry = (pkg_spec.clone(), cname.clone());
                                        if !kinds.doctest_packages.contains(&entry) {
                                            kinds.doctest_packages.push(entry);
                                        }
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
        let out = cargo_cmd(canonical_root, None, None, None)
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

fn cargo_metadata(ws_root: &Path, locked: bool) -> Result<serde_json::Value> {
    let mut cmd = cargo_cmd(ws_root, None, None, None);
    cmd.args(["metadata", "--format-version", "1"]);
    if locked {
        cmd.arg("--locked");
    }
    let out = cmd.output()?;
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

/// Map every package ID whose `manifest_path` resides inside `canonical_root`
/// (including both workspace members and in-repo path dependencies such as
/// `tests/dep`) to its package directory.
fn package_dirs_by_id(
    meta: &serde_json::Value,
    canonical_root: &Path,
) -> BTreeMap<String, PathBuf> {
    let mut map = BTreeMap::new();
    if let Some(pkgs) = meta.get("packages").and_then(|v| v.as_array()) {
        for pkg in pkgs {
            if let (Some(id), Some(manifest)) = (
                pkg.get("id").and_then(|v| v.as_str()),
                pkg.get("manifest_path").and_then(|v| v.as_str()),
            ) && let Some(parent) = Path::new(manifest).parent()
                && std::fs::canonicalize(parent)
                    .is_ok_and(|canon| canon.starts_with(canonical_root))
            {
                map.insert(id.to_owned(), parent.to_path_buf());
            }
        }
    }
    map
}

#[allow(clippy::too_many_arguments)]
fn run_cargo_prod_build(
    ws_root: &Path,
    canonical_root: &Path,
    target_dir: &Path,
    mir_wrapper: &Path,
    locked: bool,
    cargo_args: &[String],
    pkg_dirs: &BTreeMap<String, PathBuf>,
    target_kinds: &TargetKinds,
    snap: &mut TreeSnapshot,
) -> Result<BTreeMap<TargetKey, BTreeMap<String, String>>> {
    if !target_kinds.has_lib && !target_kinds.has_bins && !target_kinds.has_examples {
        return Ok(BTreeMap::new());
    }
    // Use `cargo build` (not `cargo check`) so non-workspace path dependencies
    // emit full `rlib`s with optimized MIR rather than metadata-only `.rmeta`
    // files that fail workspace `--emit=mir`.
    let mut cmd = cargo_cmd(ws_root, Some(target_dir), Some(mir_wrapper), None);
    cmd.args(["build", "--workspace", "--message-format=json"]);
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
    cmd.args(cargo_args);
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(format!(
            "cargo build failed while inspecting production Cargo inputs: {}",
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
                collect_build_script_inputs(&msg, pkg_dirs, canonical_root, target_dir, snap);
            }
            Some("compiler-artifact") => {
                let is_test = msg
                    .pointer("/profile/test")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if is_test {
                    continue;
                }
                if let Some(manifest) = msg.get("manifest_path").and_then(|v| v.as_str()) {
                    record_path_and_symlink_prefixes(
                        Path::new(manifest),
                        canonical_root,
                        &mut snap.prod_inputs,
                    );
                }
                let Some(key) = artifact_target_key(&msg, canonical_root) else {
                    continue;
                };
                let target_deps = snap.target_prod_inputs.entry(key.clone()).or_default();
                for dep_path in artifact_dep_files(&msg) {
                    for rel in parse_dep_info(&dep_path, ws_root, canonical_root) {
                        snap.prod_inputs.insert(rel.clone());
                        target_deps.insert(rel);
                    }
                }
                if let Some(mir_path) = artifact_mir_file(&msg)
                    && let Ok(txt) = std::fs::read_to_string(&mir_path)
                {
                    let blocks = parse_mir_blocks(&txt, canonical_root, target_dir);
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
    cfg_log: &Path,
    locked: bool,
    cargo_args: &[String],
    pkg_dirs: &BTreeMap<String, PathBuf>,
    prod_mir: &BTreeMap<TargetKey, BTreeMap<String, String>>,
    snap: &mut TreeSnapshot,
) -> Result<()> {
    let mut cmd = cargo_cmd(ws_root, Some(target_dir), Some(mir_wrapper), Some(cfg_log));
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
    cmd.args(cargo_args);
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
        if msg.get("reason").and_then(|v| v.as_str()) != Some("compiler-artifact") {
            continue;
        }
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
            snap.test_inputs.extend(deps);
            continue;
        }
        snap.test_inputs.extend(deps.iter().cloned());
        if let Some(src_rel) = artifact_src_rel(&msg, canonical_root) {
            snap.target_src_paths.insert(key.clone(), src_rel);
        }
        if let Some(ws_src_rel) = artifact_src_rel(&msg, ws_root) {
            snap.target_ws_src_paths.insert(key.clone(), ws_src_rel);
        }

        let Some(exe) = msg.get("executable").and_then(|v| v.as_str()) else {
            continue;
        };
        let suffix = extra_filename_suffix(Path::new(exe));
        let is_libtest = suffix
            .as_deref()
            .is_some_and(|s| libtest_suffixes.contains(s));
        if !is_libtest {
            if let Some(mir_path) = artifact_mir_file(&msg)
                && let Ok(txt) = std::fs::read_to_string(&mir_path)
            {
                let blocks = parse_mir_blocks(&txt, canonical_root, target_dir);
                snap.harness_false_mir.insert(key.clone(), blocks);
            }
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
            let test_blocks = parse_mir_blocks(&txt, canonical_root, target_dir);
            let prod_blocks = prod_mir.get(&key);
            for (sym, body) in test_blocks {
                if is_harness_plumbing(&sym) {
                    continue;
                }
                let unchanged_in_prod = prod_blocks.and_then(|p| p.get(&sym)) == Some(&body);
                if !unchanged_in_prod {
                    snap.test_only_mir.insert((key.clone(), sym), body);
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_cargo_doctest_list(
    ws_root: &Path,
    canonical_root: &Path,
    target_dir: &Path,
    locked: bool,
    cargo_args: &[String],
    pkg_dirs: &BTreeMap<String, PathBuf>,
    pkg_spec: &str,
    crate_name: &str,
    ignored_only: bool,
    snap: &mut TreeSnapshot,
) -> Result<()> {
    let mut cmd = cargo_cmd(ws_root, Some(target_dir), None, None);
    cmd.args(["test", "-p", pkg_spec, "--doc"]);
    if locked {
        cmd.arg("--locked");
    }
    cmd.args(cargo_args);
    cmd.args(["--", "--list"]);
    if ignored_only {
        cmd.arg("--ignored");
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(format!(
            "cargo test -p {pkg_spec} --doc -- --list failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }

    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let trimmed = line.trim();
        let Some(entry) = trimmed.strip_suffix(": test") else {
            continue;
        };
        let Some((raw_file, rest)) = entry.split_once(" - ") else {
            continue;
        };
        let item = strip_doctest_line_number(rest);
        let raw_trimmed = raw_file.trim();
        let repo_rel = canonicalize_to_rel(raw_trimmed, ws_root, canonical_root)
            .or_else(|| {
                pkg_dirs
                    .values()
                    .find_map(|dir| canonicalize_to_rel(raw_trimmed, dir, canonical_root))
            })
            .unwrap_or_else(|| normalize_slash_path(raw_trimmed));
        let ws_rel = canonicalize_to_rel(raw_trimmed, ws_root, ws_root)
            .unwrap_or_else(|| normalize_slash_path(raw_trimmed));
        if !ignored_only {
            snap.doctest_files.insert(repo_rel);
            snap.doctest_crates.insert(crate_name.to_owned());
            *snap
                .doctests
                .entry((crate_name.to_owned(), ws_rel, item))
                .or_insert(0) += 1;
        } else {
            *snap
                .ignored_doctests
                .entry((crate_name.to_owned(), ws_rel, item))
                .or_insert(0) += 1;
        }
    }
    Ok(())
}
