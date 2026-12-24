//! Repository-wide Rust source discovery and cross-revision re-export diffing
//! for negative-run planning.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use super::{Result, cargo, git_bytes, inline, removal, toml, tree};

/// Result of transitively discovering all Rust source files in a revision.
pub(super) struct DiscoveredSources {
    pub(super) rust_sources: BTreeSet<String>,
    pub(super) prod_reachable_sources: BTreeSet<String>,
    pub(super) prod_data_inputs: BTreeSet<String>,
    pub(super) has_unresolved_prod_data_include: bool,
    pub(super) explicit_cargo_test_targets: BTreeSet<String>,
    pub(super) gated_or_disabled_test_paths: BTreeSet<String>,
    pub(super) doc_include_files: BTreeSet<String>,
    pub(super) manifest_dirs: BTreeSet<String>,
    pub(super) logical_aliases: BTreeMap<String, Vec<String>>,
    pub(super) extra_include_names: BTreeSet<String>,
    pub(super) extra_include_wrappers: BTreeSet<String>,
    pub(super) extra_data_include_names: BTreeSet<String>,
    pub(super) extra_data_wrapper_names: BTreeSet<String>,
    pub(super) shadowed_tool_namespaces: BTreeSet<String>,
    pub(super) proc_macro_files: BTreeSet<String>,
    pub(super) has_local_proc_macro: bool,
    pub(super) has_unresolved_include: bool,
    pub(super) has_dynamic_macro_alias: bool,
}

fn record_alias(aliases: &mut BTreeMap<String, Vec<String>>, target: &str, logical: &str) -> bool {
    if logical == target {
        return false;
    }
    let entry = aliases.entry(target.to_owned()).or_default();
    if entry.iter().any(|existing| existing == logical) {
        return false;
    }
    entry.push(logical.to_owned());
    true
}

/// Compare structural binding signatures (`use`, `mod` headers/order/`#[path]`/
/// `#[cfg]`/`#[macro_use]`, `extern crate`, `macro_rules!` defs/order, and
/// `include!`) between `base` and `head` whenever `head` contains any
/// test/cfg/include alias or test-generating `macro_rules!`. Pure function-body
/// edits keep identical structural signatures and pass; ANY structural binding
/// or lexical-ordering change in a repo with active dangerous symbols fails
/// closed.
#[allow(clippy::too_many_arguments)]
pub(super) fn check_newly_dangerous_reexports(
    repo: &Path,
    base: &str,
    head: &str,
    head_tree: &tree::TreeIndex,
    head_rust_sources: &BTreeSet<String>,
    head_logical_aliases: &BTreeMap<String, Vec<String>>,
    extra_include_names: &BTreeSet<String>,
    extra_include_wrappers: &BTreeSet<String>,
    has_unresolved_include: bool,
) -> Result<()> {
    let mut head_scan = inline::RepoScan::default();
    for rel in head_rust_sources {
        let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{head}:{rel}")]) else {
            continue;
        };
        if let Ok(src) = std::str::from_utf8(&bytes) {
            let logical = head_logical_aliases
                .get(rel)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            head_scan.ingest_file(
                rel,
                logical,
                src,
                extra_include_names,
                extra_include_wrappers,
                head_tree,
            );
        }
    }
    let head_symbols = head_scan.dangerous_symbols();
    if head_symbols.is_empty() && !head_scan.has_dynamic_macro_alias() && !has_unresolved_include {
        return Ok(());
    }

    let base_tree = tree::TreeIndex::load(repo, base)?;
    let base_disc = collect_rust_source_paths(repo, base, &base_tree)?;
    let mut base_scan = inline::RepoScan::default();
    for rel in &base_disc.rust_sources {
        let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{base}:{rel}")]) else {
            continue;
        };
        if let Ok(src) = std::str::from_utf8(&bytes) {
            let logical = base_disc
                .logical_aliases
                .get(rel)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            base_scan.ingest_file(
                rel,
                logical,
                src,
                &base_disc.extra_include_names,
                &base_disc.extra_include_wrappers,
                &base_tree,
            );
        }
    }
    if head_scan.structural_sig() == base_scan.structural_sig()
        && head_symbols == base_scan.dangerous_symbols()
    {
        return Ok(());
    }
    if head_scan.has_dynamic_macro_alias() {
        return Err(
            "repository contains a macro synthesizing dynamic `use ... as $alias` re-exports alongside structural binding changes; move tests into a dedicated test file".into(),
        );
    }
    if has_unresolved_include {
        return Err(
            "repository contains an unresolvable `include!(...)` or include wrapper alongside structural binding changes; move tests into a dedicated test file".into(),
        );
    }

    for rel in head_rust_sources {
        let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{head}:{rel}")]) else {
            continue;
        };
        let Ok(src) = std::str::from_utf8(&bytes) else {
            return Err(format!(
                "{rel}: non-UTF-8 Rust source alongside changed binding structure"
            )
            .into());
        };
        if inline::file_mentions_macro_or_attr(src, &head_symbols) {
            return Err(format!(
                "{rel}: caller references a test/cfg/include alias or test-generating macro alongside structural `use`/`mod`/`macro_rules!` changes; move tests into a dedicated test file"
            )
            .into());
        }
    }
    Ok(())
}

/// Transitively discover every Rust source file in `rev` and all canonical
/// symlink logical paths through which they can be opened (`.rs` symlinks,
/// `Cargo.toml` target `path = "..."`, `#[path = "..."]`, `include!("...")`,
/// cross-file `include` aliases, and `macro_rules!` wrappers around `include!`).
pub(super) fn collect_rust_source_paths(
    repo: &Path,
    rev: &str,
    tree_idx: &tree::TreeIndex,
) -> Result<DiscoveredSources> {
    let mut discovered: BTreeSet<String> = BTreeSet::new();
    let mut prod_reachable_sources: BTreeSet<String> = BTreeSet::new();
    let mut prod_data_inputs: BTreeSet<String> = BTreeSet::new();
    let mut has_unresolved_prod_data_include = false;
    let mut explicit_cargo_test_targets: BTreeSet<String> = BTreeSet::new();
    let mut gated_or_disabled_test_paths: BTreeSet<String> = BTreeSet::new();
    let mut doc_include_files: BTreeSet<String> = BTreeSet::new();
    let mut manifest_dirs: BTreeSet<String> = BTreeSet::new();
    let mut package_dirs: BTreeSet<String> = BTreeSet::new();
    let mut logical_aliases: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut shadowed_tool_namespaces: BTreeSet<String> = BTreeSet::new();
    let mut proc_macro_files: BTreeSet<String> = BTreeSet::new();
    let mut has_local_proc_macro = false;
    let mut has_unresolved_include = false;
    let repo_has_non_ascii_path = tree_idx.all_paths().any(|p| !p.is_ascii());

    for rel in tree_idx.all_paths() {
        if rel.ends_with(".rs") {
            if let Some(res) = tree_idx.resolve_with_links(rel)? {
                record_alias(&mut logical_aliases, &res.target, &res.logical);
                discovered.insert(res.target);
            }
        } else if rel == "Cargo.toml" || rel.ends_with("/Cargo.toml") {
            let manifest_dir = match rel.rsplit_once('/') {
                Some((d, _)) => d,
                None => "",
            };
            let Some(resolved_manifest) = tree_idx.resolve(rel)? else {
                continue;
            };
            let Ok(bytes) = git_bytes(
                repo,
                &["cat-file", "blob", &format!("{rev}:{resolved_manifest}")],
            ) else {
                continue;
            };
            let Ok(toml_src) = std::str::from_utf8(&bytes) else {
                has_unresolved_include = true;
                continue;
            };
            if toml::has_auto_integration_tests(toml_src) {
                manifest_dirs.insert(manifest_dir.to_owned());
            }
            if toml::has_package_section(toml_src) {
                package_dirs.insert(manifest_dir.to_owned());
            }
            let (target_paths, _, ok) = cargo::extract_cargo_paths(toml_src);
            if !ok {
                has_unresolved_include = true;
            }
            shadowed_tool_namespaces.extend(cargo::extract_cargo_tool_deps(toml_src));
            if cargo::is_cargo_proc_macro(toml_src) {
                has_local_proc_macro = true;
            }
            for prod_target in cargo::extract_cargo_prod_targets(toml_src) {
                let raw = if manifest_dir.is_empty() {
                    prod_target
                } else {
                    format!("{manifest_dir}/{prod_target}")
                };
                if let Some(res) = tree_idx.resolve_with_links(&raw)? {
                    prod_reachable_sources.insert(res.target);
                }
            }
            for test_target in cargo::extract_cargo_explicit_test_targets(toml_src) {
                let raw = if manifest_dir.is_empty() {
                    test_target
                } else {
                    format!("{manifest_dir}/{test_target}")
                };
                if let Some(res) = tree_idx.resolve_with_links(&raw)? {
                    explicit_cargo_test_targets.insert(res.target);
                    explicit_cargo_test_targets.insert(res.logical);
                }
            }
            for gated in toml::extract_gated_or_disabled_test_targets(toml_src) {
                let raw = if manifest_dir.is_empty() {
                    gated
                } else {
                    format!("{manifest_dir}/{gated}")
                };
                if let Some(res) = tree_idx.resolve_with_links(&raw)? {
                    gated_or_disabled_test_paths.insert(res.target);
                    gated_or_disabled_test_paths.insert(res.logical);
                }
            }
            for target_path in target_paths {
                let raw = if manifest_dir.is_empty() {
                    target_path
                } else {
                    format!("{manifest_dir}/{target_path}")
                };
                if let Some(res) = tree_idx.resolve_with_links(&raw)? {
                    record_alias(&mut logical_aliases, &res.target, &res.logical);
                    discovered.insert(res.target);
                } else if !raw.is_ascii() && repo_has_non_ascii_path {
                    has_unresolved_include = true;
                }
            }
        }
    }

    // Seed `prod_reachable_sources` from implicit Cargo package production
    // roots (`src/lib.rs`, `src/main.rs`, `src/bin/*.rs`, `src/bin/*/main.rs`)
    // and non-test-path `.rs` files, NEVER from `tests/...` integration tests
    // (unless explicitly declared as `[lib]`/`[[bin]]`/`[[example]]` above).
    for rel in tree_idx.all_paths() {
        if !rel.ends_with(".rs") {
            continue;
        }
        let is_implicit_pkg_prod = package_dirs.iter().any(|pkg| {
            let sub = if pkg.is_empty() {
                Some(rel.as_str())
            } else {
                rel.strip_prefix(&format!("{pkg}/"))
            };
            let Some(sub) = sub else {
                return false;
            };
            if sub == "src/lib.rs" || sub == "src/main.rs" {
                return true;
            }
            for dir_prefix in ["src/bin/", "examples/", "benches/"] {
                if let Some(after) = sub.strip_prefix(dir_prefix) {
                    let parts: Vec<&str> = after.split('/').collect();
                    if parts.len() == 1 || (parts.len() == 2 && parts[1] == "main.rs") {
                        return true;
                    }
                }
            }
            false
        });
        let is_non_test_src = package_dirs.is_empty()
            && !rel.starts_with("tests/")
            && !rel.contains("/tests/")
            && !rel.ends_with("/tests.rs")
            && rel != "tests.rs"
            && !rel.ends_with("_test.rs")
            && !rel.ends_with("_tests.rs");
        if (is_implicit_pkg_prod || is_non_test_src)
            && let Some(res) = tree_idx.resolve_with_links(rel)?
        {
            prod_reachable_sources.insert(res.target);
        }
    }

    let mut extra_include_names: BTreeSet<String> = BTreeSet::new();
    let mut extra_include_wrappers: BTreeSet<String> = BTreeSet::new();
    let mut extra_data_include_names: BTreeSet<String> = BTreeSet::new();
    let mut extra_data_wrapper_names: BTreeSet<String> = BTreeSet::new();
    let mut has_dynamic_macro_alias = false;
    let empty_names = BTreeSet::new();
    loop {
        let mut scan = inline::RepoScan::default();
        for rel in &discovered {
            let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{rev}:{rel}")]) else {
                continue;
            };
            if let Ok(src) = std::str::from_utf8(&bytes) {
                let logical = logical_aliases.get(rel).map(Vec::as_slice).unwrap_or(&[]);
                scan.ingest_file(rel, logical, src, &empty_names, &empty_names, tree_idx);
            }
        }
        if scan.has_dynamic_macro_alias() {
            has_dynamic_macro_alias = true;
            has_unresolved_include = true;
        }
        if scan.has_local_proc_macro() {
            has_local_proc_macro = true;
        }
        proc_macro_files.extend(scan.proc_macro_files().iter().cloned());
        shadowed_tool_namespaces.extend(scan.shadowed_tool_namespaces());
        if shadowed_tool_namespaces.contains("core") || shadowed_tool_namespaces.contains("std") {
            shadowed_tool_namespaces.extend(scan.std_core_imported_derives().iter().cloned());
        }
        let (next_names, next_wrappers) = scan.include_dispatch_names();
        let (next_data_names, next_data_wrappers) = scan.data_include_dispatch_names();
        let names_grew = next_names != extra_include_names
            || next_wrappers != extra_include_wrappers
            || next_data_names != extra_data_include_names
            || next_data_wrappers != extra_data_wrapper_names;
        extra_include_names = next_names;
        extra_include_wrappers = next_wrappers;
        extra_data_include_names = next_data_names;
        extra_data_wrapper_names = next_data_wrappers;

        let mut added_any = false;
        let snapshot: Vec<String> = discovered.iter().cloned().collect();
        for rel in snapshot {
            let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{rev}:{rel}")]) else {
                continue;
            };
            let Ok(src) = std::str::from_utf8(&bytes) else {
                continue;
            };
            let mut base_paths = vec![rel.clone()];
            if let Some(aliases) = logical_aliases.get(&rel) {
                base_paths.extend(aliases.iter().cloned());
            }
            match inline::extract_external_mods(src) {
                Ok(exts) => {
                    for ext in exts {
                        for bp in &base_paths {
                            let has_non_ascii = !bp.is_ascii()
                                || !ext.name.is_ascii()
                                || ext.scope.iter().any(|s| !s.is_ascii())
                                || ext.path_attrs.iter().any(|s| !s.is_ascii());
                            if has_non_ascii && repo_has_non_ascii_path {
                                // rustc NFC-normalizes non-ASCII module names
                                // when resolving filesystem paths (e.g.
                                // `cafe\u{301}` -> `café/`), so treat non-ASCII
                                // module lookups as unresolved when the tree
                                // contains non-ASCII paths.
                                has_unresolved_include = true;
                            }
                            match inline::external_mod_candidate_paths(bp, &ext) {
                                Ok(cands) => {
                                    for cand in cands {
                                        if let Some(res) = tree_idx.resolve_with_links(&cand)? {
                                            if record_alias(
                                                &mut logical_aliases,
                                                &res.target,
                                                &res.logical,
                                            ) {
                                                added_any = true;
                                            }
                                            if !ext.is_test_only
                                                && prod_reachable_sources.contains(&rel)
                                                && prod_reachable_sources.insert(res.target.clone())
                                            {
                                                added_any = true;
                                            }
                                            if explicit_cargo_test_targets.contains(&rel)
                                                && explicit_cargo_test_targets
                                                    .insert(res.target.clone())
                                            {
                                                added_any = true;
                                            }
                                            if discovered.insert(res.target) {
                                                added_any = true;
                                            }
                                        }
                                    }
                                }
                                Err(_) => has_unresolved_include = true,
                            }
                        }
                    }
                }
                Err(_) => has_unresolved_include = true,
            }
            let (inc_paths, unresolved, _) =
                inline::extract_include_paths(src, &extra_include_names, &extra_include_wrappers);
            if unresolved {
                has_unresolved_include = true;
            }
            for bp in &base_paths {
                let base_dir = match bp.rsplit_once('/') {
                    Some((d, _)) => d,
                    None => "",
                };
                for inc in &inc_paths {
                    let raw = if base_dir.is_empty() {
                        inc.clone()
                    } else {
                        format!("{base_dir}/{inc}")
                    };
                    if let Some(res) = tree_idx.resolve_with_links(&raw)? {
                        if record_alias(&mut logical_aliases, &res.target, &res.logical) {
                            added_any = true;
                        }
                        if prod_reachable_sources.contains(&rel)
                            && prod_reachable_sources.insert(res.target.clone())
                        {
                            added_any = true;
                        }
                        if explicit_cargo_test_targets.contains(&rel)
                            && explicit_cargo_test_targets.insert(res.target.clone())
                        {
                            added_any = true;
                        }
                        if discovered.insert(res.target) {
                            added_any = true;
                        }
                    } else if !raw.is_ascii() && repo_has_non_ascii_path {
                        has_unresolved_include = true;
                    }
                }
            }
            let (doc_incs, doc_unres) = inline::extract_doc_include_paths(
                src,
                &extra_data_include_names,
                &extra_data_wrapper_names,
            );
            if doc_unres {
                has_unresolved_include = true;
            }
            for bp in &base_paths {
                let base_dir = match bp.rsplit_once('/') {
                    Some((d, _)) => d,
                    None => "",
                };
                for doc_inc in &doc_incs {
                    let raw = if base_dir.is_empty() {
                        doc_inc.clone()
                    } else {
                        format!("{base_dir}/{doc_inc}")
                    };
                    if let Some(res) = tree_idx.resolve_with_links(&raw)? {
                        doc_include_files.insert(res.target);
                        doc_include_files.insert(res.logical);
                    }
                }
            }
            if prod_reachable_sources.contains(&rel) {
                let (data_incs, data_unres) = inline::extract_prod_data_include_paths(
                    src,
                    &extra_data_include_names,
                    &extra_data_wrapper_names,
                );
                if data_unres {
                    has_unresolved_prod_data_include = true;
                }
                for bp in &base_paths {
                    let base_dir = match bp.rsplit_once('/') {
                        Some((d, _)) => d,
                        None => "",
                    };
                    for data_inc in &data_incs {
                        let raw = if base_dir.is_empty() {
                            data_inc.clone()
                        } else {
                            format!("{base_dir}/{data_inc}")
                        };
                        if let Some(res) = tree_idx.resolve_with_links(&raw)? {
                            prod_data_inputs.insert(res.target);
                            prod_data_inputs.insert(res.logical);
                        }
                    }
                }
            }
        }
        if !added_any && !names_grew {
            break;
        }
    }

    if has_unresolved_include || has_dynamic_macro_alias {
        // An unresolved `include!` or dynamic macro can shadow any tool
        // namespace, built-in attribute, derive, or test root.
        inline::insert_all_exemptible_names(&mut shadowed_tool_namespaces);
    }

    Ok(DiscoveredSources {
        rust_sources: discovered,
        prod_reachable_sources,
        prod_data_inputs,
        has_unresolved_prod_data_include,
        explicit_cargo_test_targets,
        gated_or_disabled_test_paths,
        doc_include_files,
        manifest_dirs,
        logical_aliases,
        extra_include_names,
        extra_include_wrappers,
        extra_data_include_names,
        extra_data_wrapper_names,
        shadowed_tool_namespaces,
        proc_macro_files,
        has_local_proc_macro,
        has_unresolved_include,
        has_dynamic_macro_alias,
    })
}

/// Transitively verify that no spliced `#[cfg(test)] mod`, copied test file
/// (including symlinked test roots), `include!`, or compile-time fixture
/// (`include_str!` / `include_bytes!`, including cross-file aliases) references
/// a file, symlink, or `..` directory that exists on `head` but is absent from
/// the negative tree (`base_tree ∪ copied_test_paths`).
#[allow(clippy::too_many_arguments)]
pub(super) fn validate_negative_tree_deps(
    repo: &Path,
    base: &str,
    head: &str,
    base_tree: &tree::TreeIndex,
    head_tree: &tree::TreeIndex,
    rust_sources: &BTreeSet<String>,
    logical_aliases: &BTreeMap<String, Vec<String>>,
    extra_include_names: &BTreeSet<String>,
    extra_include_wrappers: &BTreeSet<String>,
    extra_data_include_names: &BTreeSet<String>,
    extra_data_wrapper_names: &BTreeSet<String>,
    has_dynamic_macro_alias: bool,
    changes: &[removal::Change],
    changed_external_mods: &[(String, inline::ExternalModChange)],
    spliced_by_path: &BTreeMap<&str, &str>,
) -> Result<()> {
    if has_dynamic_macro_alias {
        return Err(
            "repository defines a macro synthesizing dynamic `use ... as $alias` re-exports whose compile-time test dependencies cannot be verified on base".into(),
        );
    }
    let copied_test_paths: BTreeSet<&str> = changes
        .iter()
        .filter(|c| !c.deletes)
        .map(|c| c.path.as_str())
        .collect();

    let mut visited: BTreeSet<(String, String)> = BTreeSet::new();
    let mut queue: VecDeque<(String, inline::ExternalModChange)> = VecDeque::new();
    let mut inc_queue: VecDeque<(String, String)> = VecDeque::new();
    let mut data_queue: VecDeque<(String, String)> = VecDeque::new();

    let check_links_and_dirs_on_base = |decl_file: &str, res: &tree::ResolvedPath| -> Result<()> {
        for (link_path, link_target) in &res.links {
            let copied_same = changes
                .iter()
                .any(|c| !c.deletes && c.path == *link_path && c.mode == "120000");
            let base_same = base_tree
                .symlinks
                .get(link_path)
                .is_some_and(|t| t == link_target);
            if !base_same && !copied_same {
                return Err(format!(
                    "{decl_file}: negative tree traverses symlink `{link_path} -> {link_target}` which is absent or differs on base and would fail compilation (E0583); place test helpers under a dedicated test path"
                )
                .into());
            }
        }
        for dir in &res.dirs {
            if !head_tree.has_dir(dir) {
                continue;
            }
            let prefix = format!("{dir}/");
            let copied_creates_dir = copied_test_paths.iter().any(|p| p.starts_with(&prefix));
            if !base_tree.has_dir(dir) && !copied_creates_dir {
                return Err(format!(
                    "{decl_file}: negative tree traverses directory `{dir}` via `..` which is absent on base and would fail compilation (E0583); place test helpers under a dedicated test path"
                )
                .into());
            }
        }
        Ok(())
    };

    for (decl_file, ext) in changed_external_mods {
        if ext.is_test_only && spliced_by_path.contains_key(decl_file.as_str()) {
            queue.push_back((decl_file.clone(), ext.clone()));
            if let Some(aliases) = logical_aliases.get(decl_file) {
                for alias in aliases {
                    queue.push_back((alias.clone(), ext.clone()));
                }
            }
        }
    }
    for (&spliced_path, &spliced_src) in spliced_by_path {
        let (incs, unresolved, _) =
            inline::extract_include_paths(spliced_src, extra_include_names, extra_include_wrappers);
        if unresolved {
            return Err(format!(
                "{spliced_path}: spliced file contains an unresolvable `include!(...)` that cannot be verified on base (E0583); use a literal path or move tests into a dedicated test file"
            )
            .into());
        }
        let (data_paths, unres_data) = inline::extract_data_include_paths(
            spliced_src,
            extra_data_include_names,
            extra_data_wrapper_names,
        );
        if unres_data {
            return Err(format!(
                "{spliced_path}: spliced file contains an unresolvable `include_str!`/`include_bytes!` that cannot be verified on base"
            )
            .into());
        }
        let mut bases = vec![spliced_path.to_owned()];
        if let Some(aliases) = logical_aliases.get(spliced_path) {
            bases.extend(aliases.iter().cloned());
        }
        for inc in incs {
            for bp in &bases {
                inc_queue.push_back((bp.clone(), inc.clone()));
            }
        }
        for dp in data_paths {
            for bp in &bases {
                data_queue.push_back((bp.clone(), dp.clone()));
            }
        }
    }
    for &test_path in &copied_test_paths {
        let Some(res) = head_tree.resolve_with_links(test_path)? else {
            continue;
        };
        let is_rust = test_path.ends_with(".rs")
            || res.target.ends_with(".rs")
            || rust_sources.contains(test_path)
            || rust_sources.contains(res.target.as_str());
        if !is_rust {
            continue;
        }
        check_links_and_dirs_on_base(test_path, &res)?;
        let resolved_target = res.target;
        if !base_tree.files.contains(resolved_target.as_str())
            && !copied_test_paths.contains(resolved_target.as_str())
        {
            return Err(format!(
                "{test_path}: symlinked test file targets added non-test file `{resolved_target}` which is absent on base"
            )
            .into());
        }
        if let Ok(bytes) = git_bytes(
            repo,
            &["cat-file", "blob", &format!("{head}:{resolved_target}")],
        ) && let Ok(src) = std::str::from_utf8(&bytes)
        {
            let mut bases = vec![test_path.to_owned()];
            if resolved_target != test_path {
                bases.push(resolved_target.clone());
            }
            if res.logical != test_path && !bases.contains(&res.logical) {
                bases.push(res.logical);
            }
            for lookup in [test_path, resolved_target.as_str()] {
                if let Some(aliases) = logical_aliases.get(lookup) {
                    for alias in aliases {
                        if !bases.contains(alias) {
                            bases.push(alias.clone());
                        }
                    }
                }
            }
            if let Ok(exts) = inline::extract_external_mods(src) {
                for ext in exts {
                    for bp in &bases {
                        queue.push_back((bp.clone(), ext.clone()));
                    }
                }
            }
            let (incs, unresolved, _) =
                inline::extract_include_paths(src, extra_include_names, extra_include_wrappers);
            if unresolved {
                return Err(format!(
                    "{test_path}: test file contains an unresolvable `include!(...)` that cannot be verified on base (E0583); use a literal path"
                )
                .into());
            }
            for inc in incs {
                for bp in &bases {
                    inc_queue.push_back((bp.clone(), inc.clone()));
                }
            }
            let (data_paths, unres_data) = inline::extract_data_include_paths(
                src,
                extra_data_include_names,
                extra_data_wrapper_names,
            );
            if unres_data {
                return Err(format!(
                    "{test_path}: test file contains an unresolvable `include_str!`/`include_bytes!` that cannot be verified on base"
                )
                .into());
            }
            for dp in data_paths {
                for bp in &bases {
                    data_queue.push_back((bp.clone(), dp.clone()));
                }
            }
        }
    }

    let enqueue_neg_children = |logical: &str,
                                target: &str,
                                caller_file: &str,
                                queue: &mut VecDeque<(String, inline::ExternalModChange)>,
                                inc_queue: &mut VecDeque<(String, String)>,
                                data_queue: &mut VecDeque<(String, String)>|
     -> Result<()> {
        let neg_src: Option<String> = if let Some(&spliced) = spliced_by_path.get(target) {
            Some(spliced.to_owned())
        } else if copied_test_paths.contains(target) {
            git_bytes(repo, &["cat-file", "blob", &format!("{head}:{target}")])
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
        } else {
            git_bytes(repo, &["cat-file", "blob", &format!("{base}:{target}")])
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
        };
        if let Some(src) = neg_src {
            let mut child_bases = vec![target.to_owned()];
            if logical != target {
                child_bases.push(logical.to_owned());
            }
            if let Some(aliases) = logical_aliases.get(target) {
                for a in aliases {
                    if !child_bases.contains(a) {
                        child_bases.push(a.clone());
                    }
                }
            }
            if let Ok(children) = inline::extract_external_mods(&src) {
                for child in children {
                    for bp in &child_bases {
                        queue.push_back((bp.clone(), child.clone()));
                    }
                    if caller_file != target && !child_bases.iter().any(|b| b == caller_file) {
                        queue.push_back((caller_file.to_owned(), child));
                    }
                }
            }
            let (incs, unresolved, _) =
                inline::extract_include_paths(&src, extra_include_names, extra_include_wrappers);
            if unresolved {
                return Err(format!(
                    "{target}: transitively reached file in negative tree contains an unresolvable `include!(...)` (E0583)"
                )
                .into());
            }
            for inc in incs {
                for bp in &child_bases {
                    inc_queue.push_back((bp.clone(), inc.clone()));
                }
            }
            let (data_paths, unres_data) = inline::extract_data_include_paths(
                &src,
                extra_data_include_names,
                extra_data_wrapper_names,
            );
            if unres_data {
                return Err(format!(
                    "{target}: transitively reached file in negative tree contains an unresolvable `include_str!`/`include_bytes!`"
                )
                .into());
            }
            for dp in data_paths {
                for bp in &child_bases {
                    data_queue.push_back((bp.clone(), dp.clone()));
                }
            }
        }
        Ok(())
    };

    while !queue.is_empty() || !inc_queue.is_empty() || !data_queue.is_empty() {
        while let Some((decl_file, ext)) = queue.pop_front() {
            if ext.has_unresolved_path {
                return Err(format!(
                    "{decl_file}: spliced `mod {};` uses a non-literal `#[path = ...]` attribute",
                    ext.name
                )
                .into());
            }
            let has_non_ascii_component = !ext.name.is_ascii()
                || ext.scope.iter().any(|s| !s.is_ascii())
                || ext
                    .ancestor_path_dirs
                    .iter()
                    .flatten()
                    .any(|s| !s.is_ascii())
                || ext.path_attrs.iter().any(|s| !s.is_ascii());
            if has_non_ascii_component
                && head_tree.all_paths().any(|p| {
                    !p.is_ascii()
                        && !base_tree.files.contains(p.as_str())
                        && !copied_test_paths.contains(p.as_str())
                })
            {
                return Err(format!(
                    "{decl_file}: spliced non-ASCII `mod {};` cannot be Unicode-NFC matched against added non-ASCII file on head (E0583); place test helpers under a dedicated ASCII test path",
                    ext.name
                )
                .into());
            }
            for raw_target in inline::external_mod_candidate_paths(&decl_file, &ext)? {
                let Some(res) = head_tree.resolve_with_links(&raw_target)? else {
                    continue;
                };
                check_links_and_dirs_on_base(&decl_file, &res)?;
                let target = res.target;
                let logical = res.logical;
                if !base_tree.files.contains(target.as_str())
                    && !copied_test_paths.contains(target.as_str())
                {
                    return Err(format!(
                        "{decl_file}: spliced `mod {};` transitively references added non-test file `{target}` which is absent on base and would fail compilation (E0583); place test helpers under a dedicated test path",
                        ext.name
                    )
                    .into());
                }
                if visited.insert((logical.clone(), target.clone())) {
                    enqueue_neg_children(
                        &logical,
                        &target,
                        &target,
                        &mut queue,
                        &mut inc_queue,
                        &mut data_queue,
                    )?;
                }
            }
        }
        while let Some((decl_file, inc)) = inc_queue.pop_front() {
            let dir = decl_file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            let raw = if dir.is_empty() {
                inc
            } else {
                format!("{dir}/{inc}")
            };
            let Some(res) = head_tree.resolve_with_links(&raw)? else {
                continue;
            };
            check_links_and_dirs_on_base(&decl_file, &res)?;
            let target = res.target;
            let logical = res.logical;
            if !base_tree.files.contains(target.as_str())
                && !copied_test_paths.contains(target.as_str())
            {
                return Err(format!(
                    "{decl_file}: spliced `include!` transitively references added non-test file `{target}` which is absent on base and would fail compilation (E0583); place test helpers under a dedicated test path"
                )
                .into());
            }
            if visited.insert((logical.clone(), target.clone())) {
                enqueue_neg_children(
                    &logical,
                    &target,
                    &decl_file,
                    &mut queue,
                    &mut inc_queue,
                    &mut data_queue,
                )?;
            }
        }
        while let Some((decl_file, dp)) = data_queue.pop_front() {
            let dir = decl_file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            let raw = if dir.is_empty() {
                dp
            } else {
                format!("{dir}/{dp}")
            };
            let Some(res) = head_tree.resolve_with_links(&raw)? else {
                continue;
            };
            check_links_and_dirs_on_base(&decl_file, &res)?;
            let target = res.target;
            if !base_tree.files.contains(target.as_str())
                && !copied_test_paths.contains(target.as_str())
            {
                return Err(format!(
                    "{decl_file}: test `include_str!`/`include_bytes!` references added non-test fixture `{target}` which is absent on base and would fail compilation; place fixtures under a dedicated test path"
                )
                .into());
            }
        }
    }
    Ok(())
}
