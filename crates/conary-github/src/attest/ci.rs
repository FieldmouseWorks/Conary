//! Git-only planning for the reusable attestation workflow. No candidate
//! hooks, filters or programs run while deriving the attested identities.
use std::process::{Command, Stdio};

mod cargo;
mod discover;
mod inline;
pub mod removal;
mod toml;
mod tree;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn git(repo: &std::path::Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn git_bytes(repo: &std::path::Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(output.stdout)
}

fn write_blob(repo: &std::path::Path, content: &[u8]) -> Result<String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["hash-object", "-w", "--no-filters", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin.write_all(content)?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(format!(
            "git hash-object failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn oid(id: &str) -> Result<()> {
    if !matches!(id.len(), 40 | 64)
        || !id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err("CI requires full lowercase git object IDs".into());
    }
    Ok(())
}

pub struct Plan {
    pub base: String,
    /// Candidate `head^{tree}` OID so `judge-negative` can verify the runner
    /// passes on `head` before trusting a failure on the negative tree.
    pub head: Option<String>,
    pub tree: Option<String>,
    pub tests: Vec<String>,
    /// Where the PR deletes a test file, the trees a failure on `tree` is
    /// judged by. Never signed.
    pub judging: Option<removal::Judging>,
}

// These are the path rules documented in ci-attestation.md. Git's glob
// pathspec implements them, including **, without a second glob engine.
const TESTS: &[&str] = &[
    ":(glob)tests/**",
    ":(glob)**/tests.rs",
    ":(glob)**/tests/**",
    ":(glob)**/test_*.py",
    ":(glob)**/*_test.*",
    ":(glob)**/*.test.ts",
    ":(glob)**/*.test.tsx",
    ":(glob)**/*.test.js",
    ":(glob)**/*.test.jsx",
    ":(glob)**/*.test.mjs",
    ":(glob)**/*.test.cjs",
    ":(glob)**/*.spec.ts",
    ":(glob)**/*.spec.tsx",
    ":(glob)**/*.spec.js",
    ":(glob)**/*.spec.jsx",
    ":(glob)**/*.spec.mjs",
    ":(glob)**/*.spec.cjs",
    ":(glob)**/*_spec.rb",
    ":(glob)src/test/**",
];

pub fn plan(repo: &std::path::Path, base: &str, head: &str) -> Result<Plan> {
    oid(base)?;
    oid(head)?;
    // Normalize non-bare subdirectory paths (e.g. `repo = checkout/src`) to
    // the repository root so `git diff-tree` pathspecs (`:(glob)tests/**`) and
    // `git ls-tree` always see full repository-relative paths.
    let normalized_repo = git(repo, &["rev-parse", "--show-toplevel"])
        .ok()
        .map(|s| {
            let trimmed = s.strip_suffix('\n').unwrap_or(&s);
            let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
            std::path::PathBuf::from(trimmed)
        })
        .filter(|p| !p.as_os_str().is_empty());
    let repo = normalized_repo.as_deref().unwrap_or(repo);
    let base = git(repo, &["merge-base", base, head])?.trim().to_owned();
    let mut changes = removal::changes(repo, &base, head, true)?;
    let all = removal::changes(repo, &base, head, false)?;

    struct PendingInline<'a> {
        change: &'a removal::Change,
        adds_tests: bool,
        spliced: String,
        removed_control: Option<String>,
        restored_tree: Option<String>,
    }
    let base_tree = tree::TreeIndex::load(repo, &base)?;
    let base_disc = discover::collect_rust_source_paths(repo, &base, &base_tree)?;
    let head_tree = tree::TreeIndex::load(repo, head)?;
    // Discover ALL Rust source files in `head` regardless of extension: every
    // `.rs` file (including symlinks) plus any non-`.rs` target referenced via
    // Cargo.toml `path =`, `#[path = "..."]` module attributes, `include!("...")`,
    // cross-file `include` aliases, or `macro_rules!` wrappers around `include!`.
    let discover::DiscoveredSources {
        rust_sources,
        prod_reachable_sources,
        mut prod_data_inputs,
        has_unresolved_prod_data_include,
        mut explicit_cargo_test_targets,
        gated_or_disabled_test_paths: head_gated_tests,
        doc_include_files,
        manifest_dirs: head_manifest_dirs,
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
    } = discover::collect_rust_source_paths(repo, head, &head_tree)?;
    let base_manifest_dirs = base_disc.manifest_dirs;
    let base_gated_tests = base_disc.gated_or_disabled_test_paths;
    let base_prod_reachable = base_disc.prod_reachable_sources;
    prod_data_inputs.extend(base_disc.prod_data_inputs);
    explicit_cargo_test_targets.extend(base_disc.explicit_cargo_test_targets);
    let any_unresolved_prod_data =
        has_unresolved_prod_data_include || base_disc.has_unresolved_prod_data_include;

    // A file that is BOTH a production root/module AND an explicit Cargo
    // `[[test]]` target (e.g. `[[test]] path = "src/lib.rs"`) mixes roles and
    // cannot be split cleanly; fail closed whenever edited.
    for a in &all {
        if explicit_cargo_test_targets.contains(&a.path)
            && (prod_reachable_sources.contains(&a.path) || base_prod_reachable.contains(&a.path))
        {
            return Err(format!(
                "{}: file is both a production Cargo target and an explicit `[[test]]` target; separate production code from custom test targets",
                a.path
            )
            .into());
        }
    }

    // Promote explicit Cargo `[[test]]` targets and their transitive `mod`/
    // `include!` helper modules (e.g. `checks/basic.rs` and `checks/cases.rs`
    // for a `harness = false` test) into `changes` so edits require a negative.
    for a in &all {
        if explicit_cargo_test_targets.contains(&a.path)
            && !changes.iter().any(|c| c.path == a.path)
        {
            changes.push(a.clone());
        }
    }

    // Any path matching `is_test_path` that is actually compiled into
    // production (e.g. `src/tests.rs`, added/modified `src/bin/tests.rs`,
    // `examples/tests.rs`, `[lib] path = "tests/support/code.inc"`, or
    // `include!`/`include_str!` production inputs under `tests/` on base or
    // head) must be treated as a production source rather than copied wholesale
    // from `head` or skipped as tests-only.
    let mut prod_test_overrides = std::collections::BTreeSet::new();
    for c in &changes {
        if prod_data_inputs.contains(&c.path) {
            prod_test_overrides.insert(c.path.clone());
            continue;
        }
        if !prod_reachable_sources.contains(&c.path) && !base_prod_reachable.contains(&c.path) {
            continue;
        }
        if c.added && (c.path.ends_with(".rs") || rust_sources.contains(&c.path)) {
            let is_prod_to_prod_move = changes.iter().any(|d| {
                d.deletes
                    && d.was_mode == c.mode
                    && d.was_id == c.id
                    && base_prod_reachable.contains(&d.path)
            });
            if !is_prod_to_prod_move
                && let Ok(head_bytes) = git_bytes(repo, &["cat-file", "blob", &c.id])
                && let Ok(head_src) = std::str::from_utf8(&head_bytes)
            {
                match inline::scan_added_with_namespaces(head_src, &shadowed_tool_namespaces) {
                    Ok(scan) if scan.has_non_test_items => {
                        prod_test_overrides.insert(c.path.clone());
                    }
                    Err(_) => {
                        prod_test_overrides.insert(c.path.clone());
                    }
                    _ => {}
                }
            }
            continue;
        }
        if !c.added && !c.deletes && (c.path.ends_with(".rs") || rust_sources.contains(&c.path)) {
            let Ok(base_bytes) = git_bytes(repo, &["cat-file", "blob", &c.was_id]) else {
                continue;
            };
            let Ok(head_bytes) = git_bytes(repo, &["cat-file", "blob", &c.id]) else {
                continue;
            };
            let (Ok(base_src), Ok(head_src)) = (
                std::str::from_utf8(&base_bytes),
                std::str::from_utf8(&head_bytes),
            ) else {
                prod_test_overrides.insert(c.path.clone());
                continue;
            };
            match inline::analyze_with_namespaces(base_src, head_src, &shadowed_tool_namespaces) {
                Ok(analysis) if analysis.changes_non_test => {
                    prod_test_overrides.insert(c.path.clone());
                }
                Err(_) => {
                    // Includes both analysis errors (doctests, macros, etc.)
                    // and expression-position `include!` fragments like
                    // `include!("../tests/support/val.rs")`.
                    prod_test_overrides.insert(c.path.clone());
                }
                _ => {}
            }
        }
    }
    if !prod_test_overrides.is_empty() {
        changes.retain(|c| !prod_test_overrides.contains(&c.path));
    }
    if any_unresolved_prod_data && !changes.is_empty() {
        return Err(
            "production code uses a dynamic `include_str!`/`include_bytes!` whose target cannot be resolved while files under test paths changed; use a literal path or keep production inputs outside test paths".into(),
        );
    }

    let mut pending_inline = Vec::new();
    let mut inline_adds_tests = false;
    let mut has_non_test_change = false;
    let mut has_non_rust_non_test_edit = false;
    let mut needed_macros: std::collections::BTreeSet<(String, String)> =
        std::collections::BTreeSet::new();
    let mut needed_attrs = std::collections::BTreeSet::new();
    let mut changed_external_mods: Vec<(String, inline::ExternalModChange)> = Vec::new();

    for a in &all {
        if changes.iter().any(|c| c.path == a.path) {
            continue;
        }
        let is_rust_source = a.path.ends_with(".rs") || rust_sources.contains(a.path.as_str());
        if a.added && is_rust_source {
            let head_bytes = git_bytes(repo, &["cat-file", "blob", &a.id])?;
            let head_src = std::str::from_utf8(&head_bytes)
                .map_err(|e| format!("{}: non-UTF-8 Rust source: {e}", a.path))?;
            let scan = inline::scan_added_with_namespaces(head_src, &shadowed_tool_namespaces)
                .map_err(|e| format!("{}: {e}", a.path))?;
            if scan.has_inline_tests {
                return Err(format!(
                    "added file {} contains inline Rust tests that cannot be transplanted onto base; move tests into a dedicated test file or an existing module",
                    a.path
                )
                .into());
            }
            for mac in scan.item_macros {
                needed_macros.insert((mac, a.path.clone()));
            }
            needed_attrs.extend(scan.unknown_attrs);
            for ext in scan.external_mods {
                changed_external_mods.push((a.path.clone(), ext));
            }
            has_non_test_change = true;
            continue;
        }
        if !a.deletes && !a.added && is_rust_source {
            let base_bytes = git_bytes(repo, &["cat-file", "blob", &a.was_id])?;
            let head_bytes = git_bytes(repo, &["cat-file", "blob", &a.id])?;
            let head_src = std::str::from_utf8(&head_bytes)
                .map_err(|e| format!("{}: non-UTF-8 Rust source: {e}", a.path))?;
            let Ok(base_src) = std::str::from_utf8(&base_bytes) else {
                let scan = inline::scan_added_with_namespaces(head_src, &shadowed_tool_namespaces)
                    .map_err(|e| format!("{}: {e}", a.path))?;
                if scan.has_inline_tests {
                    return Err(format!(
                        "modified file {} replaced non-UTF-8 base with inline Rust tests that cannot be transplanted onto base; move tests into a dedicated test file",
                        a.path
                    )
                    .into());
                }
                for mac in scan.item_macros {
                    needed_macros.insert((mac, a.path.clone()));
                }
                needed_attrs.extend(scan.unknown_attrs);
                for ext in scan.external_mods {
                    changed_external_mods.push((a.path.clone(), ext));
                }
                has_non_test_change = true;
                continue;
            };
            let analysis = match inline::analyze_with_namespaces(
                base_src,
                head_src,
                &shadowed_tool_namespaces,
            ) {
                Ok(a) => a,
                Err(_)
                    if prod_reachable_sources.contains(&a.path)
                        && inline::is_pure_expr_fragment(base_src)
                        && inline::is_pure_expr_fragment(head_src) =>
                {
                    has_non_test_change = true;
                    continue;
                }
                Err(e) => return Err(format!("{}: {e}", a.path).into()),
            };
            if analysis.changes_non_test {
                has_non_test_change = true;
            }
            if analysis.adds_tests {
                inline_adds_tests = true;
            }
            for mac in analysis.item_macros {
                needed_macros.insert((mac, a.path.clone()));
            }
            needed_attrs.extend(analysis.unknown_attrs);
            for ext in analysis.changed_external_mods {
                changed_external_mods.push((a.path.clone(), ext));
            }
            if let Some(spliced) = analysis.spliced {
                pending_inline.push(PendingInline {
                    change: a,
                    adds_tests: analysis.adds_tests,
                    spliced,
                    removed_control: analysis.removed_control,
                    restored_tree: analysis.restored_tree,
                });
            }
            continue;
        }
        if !a.deletes {
            has_non_rust_non_test_edit = true;
        }
        has_non_test_change = true;
    }

    // Cross-file checks:
    // 1. Transitive external `mod name;` activation check:
    //    - When the PR would otherwise claim `none`, check ALL changed
    //      external modules.
    //    - Even when another test triggers a negative tree, ALWAYS check
    //      changed NON-test-only (`!ext.is_test_only`) external modules,
    //      because production `mod cases;` declarations are NOT spliced onto
    //      `base`, so any test inside `cases.rs` would go UNRUN in the negative
    //      tree!
    // 2. Transitive cross-file test/cfg/include alias closure and reachable
    //    test-generating macro call graph across ALL discovered Rust sources.
    // 3. Cargo manifest (`Cargo.toml`), `.cargo/config*` (and its `include`),
    //    and `build.rs` test/feature/cfg activation guard when claiming `none`.
    let base_tree = tree::TreeIndex::load(repo, &base)?;
    let has_any_negative_test = toml::adds_tests(
        &changes,
        &base_manifest_dirs,
        &base_gated_tests,
        &head_manifest_dirs,
        &head_gated_tests,
    ) || inline_adds_tests;
    let spliced_paths: std::collections::BTreeSet<&str> = pending_inline
        .iter()
        .map(|p| p.change.path.as_str())
        .collect();
    let external_to_check: Vec<(String, inline::ExternalModChange)> = changed_external_mods
        .iter()
        .filter(|(decl_file, ext)| {
            !(has_any_negative_test
                && ext.is_test_only
                && spliced_paths.contains(decl_file.as_str()))
        })
        .cloned()
        .collect();
    let check_external = !external_to_check.is_empty();
    let mut extra_repo_files: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();

    if check_external || !needed_macros.is_empty() || !needed_attrs.is_empty() {
        if check_external {
            let deleted_test_paths: std::collections::BTreeSet<&str> = changes
                .iter()
                .filter(|c| c.deletes)
                .map(|c| c.path.as_str())
                .collect();
            let deleted_test_blobs: std::collections::BTreeSet<(&str, &str, bool)> = changes
                .iter()
                .filter(|c| c.deletes)
                .map(|c| {
                    (
                        c.was_mode.as_str(),
                        c.was_id.as_str(),
                        toml::is_cargo_integration_test_root(
                            &c.path,
                            &base_manifest_dirs,
                            &base_gated_tests,
                        ),
                    )
                })
                .collect();
            let pure_moved_targets: std::collections::BTreeSet<&str> = changes
                .iter()
                .filter(|c| {
                    c.added
                        && deleted_test_blobs.contains(&(
                            c.mode.as_str(),
                            c.id.as_str(),
                            toml::is_cargo_integration_test_root(
                                &c.path,
                                &head_manifest_dirs,
                                &head_gated_tests,
                            ),
                        ))
                })
                .map(|c| c.path.as_str())
                .collect();

            let mut visited: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            let mut queue: std::collections::VecDeque<(String, inline::ExternalModChange)> =
                external_to_check.into_iter().collect();
            let mut ext_inc_queue: std::collections::VecDeque<(String, String)> =
                std::collections::VecDeque::new();
            let mut ext_logical = logical_aliases.clone();

            while !queue.is_empty() || !ext_inc_queue.is_empty() {
                while let Some((decl_file, ext)) = queue.pop_front() {
                    if ext.has_unresolved_path {
                        return Err(format!(
                            "{decl_file}: changed `mod {};` uses a non-literal `#[path = ...]` attribute that cannot be resolved statically",
                            ext.name
                        )
                        .into());
                    }
                    let mut base_paths = vec![decl_file.clone()];
                    if let Some(aliases) = ext_logical.get(&decl_file) {
                        base_paths.extend(aliases.iter().cloned());
                    }
                    // Verify that this repath's OWN previous base target
                    // resolved unambiguously and EVERY resolved base target was
                    // deleted in `changes` (so deleting a decoy file like
                    // `src/lib/tests/old.rs` while `src/tests/old.rs` remains
                    // cannot exempt a repath to a newly activated test file).
                    let mut resolved_old_count = 0usize;
                    let mut all_old_deleted = true;
                    if ext.is_pure_repath
                        && let Some(old_paths) = &ext.was_path_attrs
                    {
                        let old_ext = inline::ExternalModChange {
                            path_attrs: old_paths.clone(),
                            ..ext.clone()
                        };
                        for bp in &base_paths {
                            if let Ok(old_cands) =
                                inline::external_mod_candidate_paths(bp, &old_ext)
                            {
                                for old_raw in old_cands {
                                    if let Ok(Some(old_target)) = base_tree.resolve(&old_raw) {
                                        resolved_old_count += 1;
                                        if !deleted_test_paths.contains(old_target.as_str()) {
                                            all_old_deleted = false;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let own_old_target_deleted = resolved_old_count > 0 && all_old_deleted;
                    for bp in base_paths {
                        let candidates = inline::external_mod_candidate_paths(&bp, &ext)?;
                        for raw_target in candidates {
                            let Some(res) = head_tree.resolve_with_links(&raw_target)? else {
                                continue;
                            };
                            let target = res.target;
                            if res.logical != target {
                                let entry = ext_logical.entry(target.clone()).or_default();
                                if !entry.contains(&res.logical) {
                                    entry.push(res.logical);
                                }
                            }
                            let moved_test_repath = ext.is_pure_repath
                                && own_old_target_deleted
                                && (pure_moved_targets.contains(target.as_str())
                                    || (has_any_negative_test
                                        && changes.iter().any(|c| !c.deletes && c.path == target)));
                            if moved_test_repath {
                                continue;
                            }
                            if !visited.insert(target.clone()) {
                                continue;
                            }
                            let is_rust_test_path = target == "tests.rs"
                                || target.ends_with("/tests.rs")
                                || target.starts_with("tests/")
                                || target.contains("/tests/")
                                || target.ends_with("_test.rs");
                            if is_rust_test_path {
                                return Err(format!(
                                    "{decl_file}: changed `mod {};` declaration activates test file `{target}` without negative verification",
                                    ext.name
                                )
                                .into());
                            }
                            let Ok(bytes) =
                                git_bytes(repo, &["cat-file", "blob", &format!("{head}:{target}")])
                            else {
                                continue;
                            };
                            let Ok(src) = std::str::from_utf8(&bytes) else {
                                return Err(format!(
                                    "{decl_file}: changed `mod {};` declaration activates non-UTF-8 file `{target}`",
                                    ext.name
                                )
                                .into());
                            };
                            let scan = inline::scan_added_with_namespaces(src, &shadowed_tool_namespaces).map_err(|e| {
                                format!(
                                    "{decl_file}: changed `mod {};` activates `{target}` which cannot be verified as test-free: {e}",
                                    ext.name
                                )
                            })?;
                            if scan.has_inline_tests {
                                return Err(format!(
                                    "{decl_file}: changed `mod {};` declaration activates file `{target}` containing tests that would go unrun on base",
                                    ext.name
                                )
                                .into());
                            }
                            for mac in scan.item_macros {
                                needed_macros.insert((mac, target.clone()));
                            }
                            needed_attrs.extend(scan.unknown_attrs);
                            if !target.ends_with(".rs") {
                                extra_repo_files.insert(target.clone());
                            }
                            for child in scan.external_mods {
                                queue.push_back((target.clone(), child));
                            }
                            let (incs, unresolved, _) = inline::extract_include_paths(
                                src,
                                &extra_include_names,
                                &extra_include_wrappers,
                            );
                            if unresolved {
                                return Err(format!(
                                    "{decl_file}: changed `mod {};` activates `{target}` with an unresolvable `include!(...)`",
                                    ext.name
                                )
                                .into());
                            }
                            for inc in incs {
                                ext_inc_queue.push_back((target.clone(), inc));
                            }
                        }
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
                        && head_tree
                            .all_paths()
                            .any(|p| !p.is_ascii() && !visited.contains(p.as_str()))
                    {
                        return Err(format!(
                            "{decl_file}: changed non-ASCII `mod {};` (or non-ASCII enclosing module) cannot be Unicode-NFC matched against unvisited non-ASCII repository paths; use ASCII module names or a dedicated test file",
                            ext.name
                        )
                        .into());
                    }
                }
                while let Some((decl_file, inc)) = ext_inc_queue.pop_front() {
                    let mut base_paths = vec![decl_file.clone()];
                    if let Some(aliases) = ext_logical.get(&decl_file) {
                        base_paths.extend(aliases.iter().cloned());
                    }
                    for bp in base_paths {
                        let dir = bp.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                        let raw = if dir.is_empty() {
                            inc.clone()
                        } else {
                            format!("{dir}/{inc}")
                        };
                        let Some(res) = head_tree.resolve_with_links(&raw)? else {
                            continue;
                        };
                        let target = res.target;
                        if res.logical != target {
                            let entry = ext_logical.entry(target.clone()).or_default();
                            if !entry.contains(&res.logical) {
                                entry.push(res.logical);
                            }
                        }
                        if !visited.insert(target.clone()) {
                            continue;
                        }
                        let Ok(bytes) =
                            git_bytes(repo, &["cat-file", "blob", &format!("{head}:{target}")])
                        else {
                            continue;
                        };
                        let Ok(src) = std::str::from_utf8(&bytes) else {
                            continue;
                        };
                        let scan = inline::scan_added_with_namespaces(src, &shadowed_tool_namespaces).map_err(|e| {
                            format!(
                                "{decl_file}: included file `{target}` inside activated module cannot be verified as test-free: {e}"
                            )
                        })?;
                        if scan.has_inline_tests {
                            return Err(format!(
                                "{decl_file}: included file `{target}` inside activated module contains tests that would go unrun on base"
                            )
                            .into());
                        }
                        for mac in scan.item_macros {
                            needed_macros.insert((mac, target.clone()));
                        }
                        needed_attrs.extend(scan.unknown_attrs);
                        if !target.ends_with(".rs") {
                            extra_repo_files.insert(target.clone());
                        }
                        for child in scan.external_mods {
                            queue.push_back((target.clone(), child));
                        }
                    }
                }
            }
        }

        if !needed_macros.is_empty() || !needed_attrs.is_empty() {
            if has_local_proc_macro {
                return Err(
                    "repository defines a local proc-macro crate; non-builtin attributes, derives, and item macros cannot be statically verified as test-free; move tests into a dedicated test file".into(),
                );
            }
            if has_unresolved_include {
                return Err(
                    "repository contains an unresolvable `include!(...)` or include wrapper, so cross-file macros/attributes cannot be verified as test-free; move tests into a dedicated test file".into(),
                );
            }
            let mut repo_scan = inline::RepoScan::default();
            for rel in rust_sources.iter().chain(&extra_repo_files) {
                let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{head}:{rel}")])
                else {
                    continue;
                };
                if let Ok(src) = std::str::from_utf8(&bytes) {
                    let logical = logical_aliases.get(rel).map(Vec::as_slice).unwrap_or(&[]);
                    repo_scan.ingest_file(
                        rel,
                        logical,
                        src,
                        &extra_include_names,
                        &extra_include_wrappers,
                        &head_tree,
                    );
                }
            }
            if let Some(why) = repo_scan.check(&needed_macros, &needed_attrs) {
                return Err(format!("{why}; move tests into a dedicated test file").into());
            }
        }
    }

    if has_non_test_change {
        // Adding, deleting, or retargeting any non-test tracked git symlink
        // (mode 120000), modifying `.cargo/config*` / `build.rs` / activating
        // `Cargo.toml` fields, or changing dangerous re-exports can activate
        // tests on `head` that will go unrun on `base` even when another test
        // triggers a negative tree (because these non-test changes are NOT in
        // the negative tree).
        if let Some(sym) = all.iter().find(|a| {
            (a.mode == "120000" || a.was_mode == "120000")
                && !changes.iter().any(|c| c.path == a.path)
        }) {
            return Err(format!(
                "{}: symlink additions, removals, or retargeting alongside non-test edits can activate tests without negative verification",
                sym.path
            )
            .into());
        }
        if has_unresolved_include && has_non_rust_non_test_edit {
            return Err(
                "repository contains an unresolvable `include!(...)`, macro-wrapped include, or unparseable source alongside non-`.rs` edits that cannot be verified as test-free; use a literal include path or move tests into a dedicated test file".into(),
            );
        }
        discover::check_newly_dangerous_reexports(
            repo,
            &base,
            head,
            &head_tree,
            &rust_sources,
            &logical_aliases,
            &extra_include_names,
            &extra_include_wrappers,
            has_unresolved_include,
        )?;
    }

    // Always inspect Cargo manifests, `.cargo/config*`, build scripts, build
    // dependencies, and proc-macro crate helpers even when all edited paths
    // matched `is_test_path` (e.g. `build.rs` importing `tests/support/helper.rs`).
    if !all.is_empty() {
        if let Some(doc_edit) = all.iter().find(|a| doc_include_files.contains(&a.path)) {
            return Err(format!(
                "{}: modified file is included via `#[doc = include_str!(...)]` and may add or edit executable Rust doctests without negative verification",
                doc_edit.path
            )
            .into());
        }
        cargo::check_cargo_and_config_manifests(
            repo,
            &base,
            head,
            &extra_include_names,
            &extra_include_wrappers,
            &extra_data_include_names,
            &extra_data_wrapper_names,
            &proc_macro_files,
            &changes,
            &all,
            has_non_test_change,
        )?;
    }

    if !has_any_negative_test || !has_non_test_change {
        return Ok(Plan {
            base,
            head: None,
            tree: None,
            tests: vec![],
            judging: None,
        });
    }

    // Transitively verify that no spliced `#[cfg(test)] mod`, copied test file
    // (including symlinked test roots), `include!`, or `include_str!`/
    // `include_bytes!` fixture pulls in a file, symlink, or `..` directory
    // absent from the negative tree (`base_tree ∪ copied_test_paths`).
    if !pending_inline.is_empty() || !changes.is_empty() {
        let spliced_by_path: std::collections::BTreeMap<&str, &str> = pending_inline
            .iter()
            .map(|p| (p.change.path.as_str(), p.spliced.as_str()))
            .collect();
        discover::validate_negative_tree_deps(
            repo,
            &base,
            head,
            &base_tree,
            &head_tree,
            &rust_sources,
            &logical_aliases,
            &extra_include_names,
            &extra_include_wrappers,
            &extra_data_include_names,
            &extra_data_wrapper_names,
            has_dynamic_macro_alias,
            &changes,
            &changed_external_mods,
            &spliced_by_path,
        )?;
    }

    let mut inline_changes = Vec::with_capacity(pending_inline.len());
    let mut inline_removed_controls = Vec::new();
    let mut inline_restored_trees = Vec::new();
    let mut tests: Vec<String> = changes
        .iter()
        .filter(|c| !c.deletes)
        .map(|c| c.path.clone())
        .collect();
    for item in pending_inline {
        let spliced_id = write_blob(repo, item.spliced.as_bytes())?;
        if item.adds_tests {
            tests.push(item.change.path.clone());
        }
        let change = removal::Change {
            was_mode: item.change.was_mode.clone(),
            was_id: item.change.was_id.clone(),
            mode: item.change.mode.clone(),
            id: spliced_id,
            deletes: false,
            added: false,
            path: item.change.path.clone(),
        };
        if let (Some(ctrl), Some(restored)) = (item.removed_control, item.restored_tree) {
            let ctrl_id = write_blob(repo, ctrl.as_bytes())?;
            let restored_id = write_blob(repo, restored.as_bytes())?;
            inline_removed_controls.push(removal::Change {
                id: ctrl_id,
                ..change.clone()
            });
            inline_restored_trees.push(removal::Change {
                id: restored_id,
                ..change.clone()
            });
        }
        inline_changes.push(change);
    }
    tests.sort();

    let combined: Vec<&removal::Change> = changes.iter().chain(&inline_changes).collect();
    let tree = removal::tree_with(repo, &base, &combined)?;
    let judging = removal::judging(
        repo,
        &base,
        &changes,
        &inline_changes,
        &inline_removed_controls,
        &inline_restored_trees,
    )?;
    let head_tree_oid = git(repo, &["rev-parse", &format!("{head}^{{tree}}")])?
        .trim()
        .to_owned();
    Ok(Plan {
        base,
        head: Some(head_tree_oid),
        tree: Some(tree),
        tests,
        judging,
    })
}

/// Read the exact tested tree, rejecting a revision unrelated to its head.
pub fn tree(repo: &std::path::Path, commit: &str, head: Option<&str>) -> Result<String> {
    oid(commit)?;
    if let Some(head) = head {
        oid(head)?;
        git(repo, &["merge-base", "--is-ancestor", head, commit])?;
    }
    Ok(git(repo, &["rev-parse", &format!("{commit}^{{tree}}")])?
        .trim()
        .to_owned())
}

#[derive(serde::Deserialize, serde::Serialize)]
struct Job {
    result: String,
}

/// Summarise only job names and conclusions, excluding arbitrary outputs.
/// Empty, malformed and cancelled runs never
/// produce evidence; skipped jobs cannot turn a gate green.
pub fn summary(jobs: &str) -> Result<(super::make::Gate, String)> {
    let jobs: std::collections::BTreeMap<String, Job> = serde_json::from_str(jobs)?;
    if jobs.is_empty()
        || jobs.values().any(|j| {
            !matches!(
                j.result.as_str(),
                "success" | "failure" | "skipped" | "cancelled"
            )
        })
    {
        return Err("caller must name test jobs with Actions conclusions".into());
    }
    if jobs.values().any(|j| j.result == "cancelled") {
        return Err("cancelled runs attest nothing".into());
    }
    let result = if jobs.values().all(|j| j.result == "success") {
        super::make::Gate::Pass
    } else {
        super::make::Gate::Fail
    };
    Ok((result, serde_json::to_string(&jobs)?))
}

/// Authenticate the caller's CI wiring against its repository's reviewed
/// default branch. GitHub supplies the workflow identity; the signer supplies
/// this check, so a candidate cannot replace needs results or test invocations.
/// The entire .github tree is protected, including local reusable workflows
/// and actions that the caller can delegate to.
pub fn trusted_caller(
    repo: &std::path::Path,
    commit: &str,
    repository: &str,
    workflow_ref: &str,
    default_branch: &str,
) -> Result<()> {
    oid(commit)?;
    let path = workflow_ref
        .strip_prefix(&format!("{repository}/"))
        .and_then(|s| s.rsplit_once('@').map(|(path, _)| path))
        .filter(|p| {
            p.starts_with(".github/workflows/") && (p.ends_with(".yml") || p.ends_with(".yaml"))
        })
        .ok_or("the caller must be a workflow in the candidate's repository")?;
    if path.split('/').any(|p| p == ".." || p.is_empty()) {
        return Err("invalid caller workflow path".into());
    }
    let trusted = format!("refs/remotes/origin/{default_branch}");
    // Validate the complete ref rather than allowing rev-parse expressions.
    git(repo, &["check-ref-format", &trusted])?;
    let trusted = git(repo, &["rev-parse", "--verify", &trusted])?
        .trim()
        .to_owned();
    oid(&trusted)?;
    git(repo, &["cat-file", "-e", &format!("{trusted}:{path}")])?;
    let ci_tree = |revision: &str| -> Result<String> {
        Ok(git(
            repo,
            &["rev-parse", "--verify", &format!("{revision}:.github")],
        )?
        .trim()
        .to_owned())
    };
    if ci_tree(commit)? != ci_tree(&trusted)? {
        return Err("candidate CI wiring differs from the reviewed default branch; caller results and negative commands cannot be trusted".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
