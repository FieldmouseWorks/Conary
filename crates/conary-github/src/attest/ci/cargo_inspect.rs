//! Compiler-backed Cargo/Rust negative-run verification.
//!
//! Queries the real toolchain (`cargo metadata`, `cargo build`, `cargo test
//! --no-run -v`, `rustc --emit=mir` via `RUSTC_WORKSPACE_WRAPPER`, test binary
//! `--list` / `--list --ignored`, and unified `cargo test --workspace --doc -- --list`
//! via `RUSTDOC`) on exact git-tree checkouts materialized directly from git objects.
//!
//! Callers run `inspect_tree_with_args(repo, &plan.base_tree, ...)` and
//! old-code runtime controls BEFORE compiling or executing any candidate tree.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

mod doc_surface;
mod model;
mod parse;
mod tree;
mod verify;

pub use self::model::{
    CargoVerification, DocTargetExpectation, DocTargetKey, TargetExpectation, TargetKey,
    TreeSnapshot,
};

use self::parse::{
    MirLogKey, artifact_dep_files, artifact_mir_file, artifact_src_canon_rel, artifact_src_rel,
    artifact_target_key, canonicalize_to_rel, collect_build_script_inputs, extra_filename_suffix,
    is_harness_plumbing, lexical_to_rel, list_libtest_executable, parse_dep_info,
    parse_libtest_extra_filenames, parse_mir_blocks, read_mir_log,
    record_path_and_symlink_prefixes, strip_doctest_line_number,
};
pub use self::parse::{doctest_display_key, normalize_slash_path};
pub use self::tree::{
    RustcInvocation, extract_target_triples, hash_file_blake3, host_target_triple,
    parse_rustc_invocation, read_config_log, resolve_configured_runners, target_runner_env_var,
};
use self::tree::{materialize_tree, write_rustc_wrapper, write_rustdoc_list_wrapper};
pub use self::verify::verify_snapshots;
use super::{Plan, Result, git, oid, repo_root};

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
            base_doctests: BTreeMap::new(),
            neg_doctests: BTreeMap::new(),
            head_doctests: BTreeMap::new(),
            base_prod_hashes: BTreeMap::new(),
            neg_prod_hashes: BTreeMap::new(),
            head_prod_hashes: BTreeMap::new(),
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
    let rustdoc_wrapper = write_rustdoc_list_wrapper(work.path())?;

    let workspace_roots = discover_workspace_roots(&root, tree, &canonical_root)?;
    let mut snap = TreeSnapshot::default();

    for (idx, ws_root) in workspace_roots.iter().enumerate() {
        let locked = ws_root.join("Cargo.lock").is_file();
        let meta = cargo_metadata(ws_root, locked)?;
        let pkg_dirs = package_dirs_by_id(&meta, &canonical_root);
        let target_kinds = workspace_target_kinds(&meta);

        let prod_target = work.path().join(format!("target-prod-{idx}"));
        let prod_cfg_log = work.path().join(format!("prod-cfg-{idx}.log"));
        let prod_mir = run_cargo_prod_build(
            ws_root,
            &canonical_root,
            &prod_target,
            &mir_wrapper,
            &prod_cfg_log,
            locked,
            cargo_args,
            &pkg_dirs,
            &target_kinds,
            &mut snap,
        )?;
        // Release production build artifacts before starting test compilation
        // so both full target directories do not consume `/tmp` at once.
        let _ = std::fs::remove_dir_all(&prod_target);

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

        if target_kinds.has_doctests {
            let list_log = work.path().join(format!("doc-list-{idx}.log"));
            run_cargo_doctest_list(
                ws_root,
                &canonical_root,
                &test_target,
                &rustdoc_wrapper,
                &list_log,
                locked,
                cargo_args,
                &pkg_dirs,
                false,
                &mut snap,
            )?;
            let ign_log = work.path().join(format!("doc-ign-{idx}.log"));
            run_cargo_doctest_list(
                ws_root,
                &canonical_root,
                &test_target,
                &rustdoc_wrapper,
                &ign_log,
                locked,
                cargo_args,
                &pkg_dirs,
                true,
                &mut snap,
            )?;
        }
    }

    for rel in snap.prod_inputs.iter().chain(snap.test_inputs.iter()) {
        let p = canonical_root.join(rel);
        if p.is_file()
            && !snap.compiled_file_hashes.contains_key(rel)
            && let Some(h) = hash_file_blake3(&p)
        {
            snap.compiled_file_hashes.insert(rel.clone(), h);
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
        cmd.env("CARGO_TARGET_DIR", t)
            .env("CARGO_BUILD_BUILD_DIR", t);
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
    has_doctests: bool,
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
    cfg_log: &Path,
    locked: bool,
    cargo_args: &[String],
    pkg_dirs: &BTreeMap<String, PathBuf>,
    target_kinds: &TargetKinds,
    snap: &mut TreeSnapshot,
) -> Result<BTreeMap<TargetKey, BTreeMap<String, String>>> {
    if !target_kinds.has_lib && !target_kinds.has_bins && !target_kinds.has_examples {
        return Ok(BTreeMap::new());
    }
    let mut cmd = cargo_cmd(ws_root, Some(target_dir), Some(mir_wrapper), Some(cfg_log));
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
            format_cargo_json_failure(&out)
        )
        .into());
    }

    let mir_map = read_mir_log(cfg_log, ws_root, canonical_root, target_dir)?;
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
                    if let Some(mrel) =
                        canonicalize_to_rel(manifest, canonical_root, canonical_root)
                        && let Some(h) = hash_file_blake3(Path::new(manifest))
                    {
                        snap.compiled_file_hashes.insert(mrel, h);
                    }
                }
                if let Some(src) = msg.pointer("/target/src_path").and_then(|v| v.as_str())
                    && let Some(srel) = artifact_src_rel(&msg, canonical_root)
                    && let Some(h) = hash_file_blake3(Path::new(src))
                {
                    snap.compiled_file_hashes.insert(srel, h);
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
                let mir_path = lookup_mir_path(&mir_map, &msg, &key, false, false, canonical_root)?;
                if let Some(mir_path) = mir_path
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
            format_cargo_json_failure(&out)
        )
        .into());
    }

    let mir_map = read_mir_log(cfg_log, ws_root, canonical_root, target_dir)?;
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
        if let Some(canon_src_rel) = artifact_src_canon_rel(&msg, canonical_root) {
            snap.target_canon_src_paths
                .insert(key.clone(), canon_src_rel);
        }
        if let Some(ws_src_rel) = artifact_src_rel(&msg, ws_root) {
            snap.target_ws_src_paths.insert(key.clone(), ws_src_rel);
        }
        if let Some(src_abs) = msg.pointer("/target/src_path").and_then(|v| v.as_str())
            && let Some(h) = hash_file_blake3(Path::new(src_abs))
        {
            snap.target_src_hashes.insert(key.clone(), h.clone());
            if let Some(srel) = snap.target_src_paths.get(&key) {
                snap.compiled_file_hashes.insert(srel.clone(), h);
            }
        }
        if let Some(manifest_abs) = msg.get("manifest_path").and_then(|v| v.as_str())
            && let Some(h) = hash_file_blake3(Path::new(manifest_abs))
        {
            snap.target_manifest_hashes.insert(key.clone(), h.clone());
            snap.compiled_file_hashes
                .insert(key.manifest_rel.clone(), h);
        }

        let Some(exe) = msg.get("executable").and_then(|v| v.as_str()) else {
            continue;
        };
        let suffix = extra_filename_suffix(Path::new(exe));
        let is_libtest = suffix
            .as_deref()
            .is_some_and(|s| libtest_suffixes.contains(s));
        if !is_libtest {
            let mir_path = lookup_mir_path(&mir_map, &msg, &key, true, false, canonical_root)?;
            if let Some(mir_path) = mir_path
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

        let mir_path = lookup_mir_path(&mir_map, &msg, &key, true, true, canonical_root)?;
        if let Some(mir_path) = mir_path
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

fn lookup_mir_path(
    mir_map: &BTreeMap<MirLogKey, Vec<PathBuf>>,
    msg: &serde_json::Value,
    key: &TargetKey,
    profile_test: bool,
    is_test_flag: bool,
    canonical_root: &Path,
) -> Result<Option<PathBuf>> {
    let crate_name = key.name.replace('-', "_");
    let Some(src_rel) = artifact_src_rel(msg, canonical_root) else {
        return Ok(None);
    };
    let is_bin_like = key.kind.iter().any(|k| k == "bin")
        || (key.kind.iter().any(|k| k == "example")
            && (profile_test
                || msg
                    .pointer("/target/crate_types")
                    .and_then(|v| v.as_array())
                    .is_some_and(|arr| arr.iter().any(|c| c.as_str() == Some("bin")))));
    let bin_name = if is_bin_like {
        key.name.clone()
    } else {
        String::new()
    };
    let crate_types = if profile_test {
        Vec::new()
    } else {
        let mut types: Vec<String> = msg
            .pointer("/target/crate_types")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        types.sort();
        types.dedup();
        types
    };
    let lookup = MirLogKey {
        manifest_rel: key.manifest_rel.clone(),
        bin_name,
        crate_name,
        is_test: is_test_flag,
        crate_types,
        src_rel,
    };
    let candidates = mir_map.get(&lookup);
    if let Some(sib) = artifact_mir_file(msg) {
        if !std::fs::symlink_metadata(&sib).is_ok_and(|m| m.file_type().is_file()) {
            return Err(format!(
                "MIR sibling `{}` for target `{}` is not a regular file",
                sib.display(),
                key.name
            )
            .into());
        }
        let canon_sib = std::fs::canonicalize(&sib)?;
        if candidates.is_some_and(|c| c.contains(&canon_sib)) {
            return Ok(Some(canon_sib));
        }
        return Err(format!(
            "MIR sibling `{}` for target `{}` was not recorded by the compiler wrapper",
            canon_sib.display(),
            key.name
        )
        .into());
    }
    let Some(candidates) = candidates else {
        return Ok(None);
    };
    let artifacts: Vec<&Path> = msg
        .get("filenames")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(Path::new))
                .collect()
        })
        .unwrap_or_default();
    if artifacts.is_empty() {
        return Ok(None);
    }

    // Bind to the exact compiled Cargo artifact emitted beside each `.mir` file
    // (works across both Cargo <1.100 `deps/`/`examples/` and Cargo 1.100+
    // `build/<pkg>/<hash>/out/` layouts). Prefer exact hardlink `(dev, ino)`
    // match, falling back to identical BLAKE3 content match on copy-only FS.
    let mut hardlink_matches: Vec<PathBuf> = Vec::new();
    let mut hash_matches: Vec<PathBuf> = Vec::new();
    for mir in candidates {
        let Some(compiled) = compiled_sibling_for_mir(mir) else {
            continue;
        };
        if artifacts.iter().any(|art| same_hardlink(art, &compiled)) {
            hardlink_matches.push(mir.clone());
        } else if artifacts.iter().any(|art| same_file_hash(art, &compiled)) {
            hash_matches.push(mir.clone());
        }
    }

    let mut matched = if !hardlink_matches.is_empty() {
        hardlink_matches
    } else {
        hash_matches
    };
    if matched.len() > 1 {
        let narrowed = narrow_mir_by_target_kind(&matched, key);
        if narrowed.len() == 1 {
            matched = narrowed;
        }
    }
    match matched.len() {
        0 => Ok(None),
        1 => Ok(matched.into_iter().next()),
        n => Err(format!(
            "ambiguous MIR log lookup for target `{}` ({}): {n} records matched artifact",
            key.name, key.manifest_rel
        )
        .into()),
    }
}

fn compiled_sibling_for_mir(mir: &Path) -> Option<PathBuf> {
    let direct = mir.with_extension("");
    if std::fs::symlink_metadata(&direct).is_ok_and(|m| m.file_type().is_file()) {
        return Some(direct);
    }
    let exe = mir.with_extension("exe");
    if std::fs::symlink_metadata(&exe).is_ok_and(|m| m.file_type().is_file()) {
        return Some(exe);
    }
    None
}

fn same_hardlink(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
            return ma.file_type().is_file()
                && mb.file_type().is_file()
                && ma.dev() == mb.dev()
                && ma.ino() == mb.ino();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
    }
    false
}

fn same_file_hash(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) else {
        return false;
    };
    if !ma.file_type().is_file() || !mb.file_type().is_file() || ma.len() != mb.len() {
        return false;
    }
    hash_file_blake3(a)
        .zip(hash_file_blake3(b))
        .is_some_and(|(ha, hb)| ha == hb)
}

fn narrow_mir_by_target_kind(candidates: &[PathBuf], key: &TargetKey) -> Vec<PathBuf> {
    let is_example = key.kind.iter().any(|k| k == "example");
    let kind_prefix = if is_example { "example" } else { "bin" };
    let fp_name = format!("{kind_prefix}-{}", key.name);
    candidates
        .iter()
        .filter(|mir| {
            let Some(out_dir) = mir.parent() else {
                return false;
            };
            if let Some(unit_dir) = out_dir.parent() {
                let fp_dir = unit_dir.join("fingerprint");
                if std::fs::symlink_metadata(&fp_dir).is_ok_and(|m| m.file_type().is_dir()) {
                    return std::fs::symlink_metadata(fp_dir.join(&fp_name))
                        .is_ok_and(|m| m.file_type().is_file());
                }
            }
            let in_examples = out_dir.file_name().and_then(|n| n.to_str()) == Some("examples");
            in_examples == is_example
        })
        .cloned()
        .collect()
}

fn format_cargo_json_failure(out: &std::process::Output) -> String {
    let mut rendered = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if msg.get("reason").and_then(|v| v.as_str()) == Some("compiler-message")
            && msg.pointer("/message/level").and_then(|v| v.as_str()) == Some("error")
            && let Some(text) = msg.pointer("/message/rendered").and_then(|v| v.as_str())
        {
            rendered.push(text.trim().to_owned());
        }
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if rendered.is_empty() {
        stderr.into_owned()
    } else {
        format!("{}\n{}", rendered.join("\n"), stderr)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_cargo_doctest_list(
    ws_root: &Path,
    canonical_root: &Path,
    target_dir: &Path,
    rustdoc_wrapper: &Path,
    doc_log: &Path,
    locked: bool,
    cargo_args: &[String],
    pkg_dirs: &BTreeMap<String, PathBuf>,
    ignored_only: bool,
    snap: &mut TreeSnapshot,
) -> Result<()> {
    let _ = std::fs::remove_file(doc_log);
    let mut cmd = cargo_cmd(ws_root, Some(target_dir), None, None);
    match std::env::var("RUSTDOC") {
        Ok(prev) if !prev.is_empty() => {
            cmd.env("CONARY_PREV_RUSTDOC", prev);
        }
        _ => {
            cmd.env_remove("CONARY_PREV_RUSTDOC");
        }
    }
    cmd.env("RUSTDOC", rustdoc_wrapper);
    cmd.env("CONARY_DOC_LIST_LOG", doc_log);
    cmd.args(["test", "--workspace", "--doc"]);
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
            "cargo test --workspace --doc -- --list failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }

    let Ok(log_text) = std::fs::read_to_string(doc_log) else {
        return Ok(());
    };
    let mut current_key: Option<DocTargetKey> = None;
    for line in log_text.lines() {
        if let Some(rest) = line.strip_prefix("===CONARY_DOC_BEGIN===|") {
            let parts: Vec<&str> = rest.splitn(3, '|').collect();
            if parts.len() == 3 {
                let crate_name = parts[0].trim().to_owned();
                let manifest_dir = parts[1].trim();
                let src_arg = parts[2].trim();
                let manifest_abs = if manifest_dir.is_empty() {
                    ws_root.join("Cargo.toml")
                } else {
                    Path::new(manifest_dir).join("Cargo.toml")
                };
                let manifest_rel =
                    canonicalize_to_rel(&manifest_abs.to_string_lossy(), ws_root, canonical_root)
                        .unwrap_or_else(|| "Cargo.toml".to_owned());
                let key = DocTargetKey {
                    manifest_rel,
                    crate_name,
                };
                if !ignored_only {
                    let src_full = if Path::new(src_arg).is_absolute() {
                        PathBuf::from(src_arg)
                    } else {
                        ws_root.join(src_arg)
                    };
                    let src_rel = lexical_to_rel(&src_full, canonical_root)
                        .or_else(|| canonicalize_to_rel(src_arg, ws_root, canonical_root))
                        .unwrap_or_else(|| normalize_slash_path(src_arg));
                    let ws_src_rel = lexical_to_rel(&src_full, ws_root)
                        .or_else(|| canonicalize_to_rel(src_arg, ws_root, ws_root))
                        .unwrap_or_else(|| normalize_slash_path(src_arg));
                    let src_hash = hash_file_blake3(&src_full).unwrap_or_default();
                    let manifest_hash = hash_file_blake3(&manifest_abs).unwrap_or_default();
                    snap.doctest_target_meta
                        .insert(key.clone(), (src_rel, ws_src_rel, src_hash, manifest_hash));
                }
                current_key = Some(key);
            }
            continue;
        }
        if line == "===CONARY_DOC_END===" {
            current_key = None;
            continue;
        }
        let Some(key) = current_key.as_ref() else {
            continue;
        };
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
            snap.doctest_files.insert(repo_rel.clone());
            snap.doctest_files_by_target
                .entry(key.clone())
                .or_default()
                .insert(repo_rel);
            *snap
                .doctests
                .entry((key.clone(), ws_rel, item))
                .or_insert(0) += 1;
        } else {
            *snap
                .ignored_doctests
                .entry((key.clone(), ws_rel, item))
                .or_insert(0) += 1;
        }
    }
    Ok(())
}
