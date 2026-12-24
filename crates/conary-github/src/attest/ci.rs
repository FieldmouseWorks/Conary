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

/// Whether the test changes add or change a test beyond pure moves. An
/// added test path is a move only when the same revision deletes a test
/// path with the identical mode and blob ID, each deletion accounting for
/// one addition at most. No similarity score: a file edited as it moved,
/// or moved in from a path that is no test path, still counts.
fn adds_tests(tests: &[removal::Change]) -> bool {
    let mut deleted = std::collections::HashMap::<(&str, &str), usize>::new();
    for change in tests.iter().filter(|c| c.deletes) {
        *deleted
            .entry((&change.was_mode, &change.was_id))
            .or_default() += 1;
    }
    tests.iter().any(|change| {
        if change.deletes {
            return false;
        }
        if !change.added {
            return true;
        }
        match deleted.get_mut(&(change.mode.as_str(), change.id.as_str())) {
            Some(left) if *left > 0 => {
                *left -= 1;
                false
            }
            _ => true,
        }
    })
}

pub fn plan(repo: &std::path::Path, base: &str, head: &str) -> Result<Plan> {
    oid(base)?;
    oid(head)?;
    let base = git(repo, &["merge-base", base, head])?.trim().to_owned();
    let changes = removal::changes(repo, &base, head, true)?;
    let all = removal::changes(repo, &base, head, false)?;

    struct PendingInline<'a> {
        change: &'a removal::Change,
        adds_tests: bool,
        spliced: String,
        removed_control: Option<String>,
        restored_tree: Option<String>,
    }
    let head_tree = tree::TreeIndex::load(repo, head)?;
    // Discover ALL Rust source files in `head` regardless of extension: every
    // `.rs` file (including symlinks) plus any non-`.rs` target referenced via
    // Cargo.toml `path =`, `#[path = "..."]` module attributes, `include!("...")`,
    // cross-file `include` aliases, or `macro_rules!` wrappers around `include!`.
    let discover::DiscoveredSources {
        rust_sources,
        logical_aliases,
        extra_include_names,
        has_unresolved_include,
    } = discover::collect_rust_source_paths(repo, head, &head_tree)?;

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
            let scan = inline::scan_added(head_src).map_err(|e| format!("{}: {e}", a.path))?;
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
                let scan = inline::scan_added(head_src).map_err(|e| format!("{}: {e}", a.path))?;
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
            let analysis =
                inline::analyze(base_src, head_src).map_err(|e| format!("{}: {e}", a.path))?;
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
    let has_any_negative_test = adds_tests(&changes) || inline_adds_tests;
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
            let deleted_test_blobs: std::collections::BTreeSet<(&str, &str)> = changes
                .iter()
                .filter(|c| c.deletes)
                .map(|c| (c.was_mode.as_str(), c.was_id.as_str()))
                .collect();
            let pure_moved_targets: std::collections::BTreeSet<&str> = changes
                .iter()
                .filter(|c| {
                    c.added && deleted_test_blobs.contains(&(c.mode.as_str(), c.id.as_str()))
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
                            let scan = inline::scan_added(src).map_err(|e| {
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
                            let (incs, unresolved, _) =
                                inline::extract_include_paths(src, &extra_include_names);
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
                        let scan = inline::scan_added(src).map_err(|e| {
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
            let mut repo_scan = inline::RepoScan::default();
            for rel in rust_sources.iter().chain(&extra_repo_files) {
                let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{head}:{rel}")])
                else {
                    continue;
                };
                if let Ok(src) = std::str::from_utf8(&bytes) {
                    let logical = logical_aliases.get(rel).map(Vec::as_slice).unwrap_or(&[]);
                    repo_scan.ingest_file(rel, logical, src, &extra_include_names, &head_tree);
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
        )?;
        cargo::check_cargo_and_config_manifests(repo, &base, head, &extra_include_names, &all)?;
    }

    if !has_any_negative_test || !has_non_test_change {
        return Ok(Plan {
            base,
            tree: None,
            tests: vec![],
            judging: None,
        });
    }

    // Transitively verify that no spliced `#[cfg(test)] mod` or copied test
    // file pulls in a module whose file exists in `head` (`head_tree`) but is
    // absent from the negative tree (`base_tree ∪ copied_test_paths`), which
    // would fail compilation with `E0583` before any test executes.
    if !pending_inline.is_empty() || !changes.is_empty() {
        let spliced_by_path: std::collections::BTreeMap<&str, &str> = pending_inline
            .iter()
            .map(|p| (p.change.path.as_str(), p.spliced.as_str()))
            .collect();
        let copied_test_paths: std::collections::BTreeSet<&str> = changes
            .iter()
            .filter(|c| !c.deletes)
            .map(|c| c.path.as_str())
            .collect();

        let mut visited: std::collections::BTreeSet<(String, String)> =
            std::collections::BTreeSet::new();
        let mut queue: std::collections::VecDeque<(String, inline::ExternalModChange)> =
            std::collections::VecDeque::new();
        let mut inc_queue: std::collections::VecDeque<(String, String)> =
            std::collections::VecDeque::new();

        for (decl_file, ext) in &changed_external_mods {
            if ext.is_test_only && spliced_by_path.contains_key(decl_file.as_str()) {
                queue.push_back((decl_file.clone(), ext.clone()));
                if let Some(aliases) = logical_aliases.get(decl_file) {
                    for alias in aliases {
                        queue.push_back((alias.clone(), ext.clone()));
                    }
                }
            }
        }
        for (&spliced_path, &spliced_src) in &spliced_by_path {
            let (incs, unresolved, _) =
                inline::extract_include_paths(spliced_src, &extra_include_names);
            if unresolved {
                return Err(format!(
                    "{spliced_path}: spliced file contains an unresolvable `include!(...)` that cannot be verified on base (E0583); use a literal path or move tests into a dedicated test file"
                )
                .into());
            }
            for inc in incs {
                inc_queue.push_back((spliced_path.to_owned(), inc.clone()));
                if let Some(aliases) = logical_aliases.get(spliced_path) {
                    for alias in aliases {
                        inc_queue.push_back((alias.clone(), inc.clone()));
                    }
                }
            }
        }
        for &test_path in &copied_test_paths {
            if !test_path.ends_with(".rs") && !rust_sources.contains(test_path) {
                continue;
            }
            if let Ok(bytes) =
                git_bytes(repo, &["cat-file", "blob", &format!("{head}:{test_path}")])
                && let Ok(src) = std::str::from_utf8(&bytes)
            {
                if let Ok(exts) = inline::extract_external_mods(src) {
                    for ext in exts {
                        queue.push_back((test_path.to_owned(), ext.clone()));
                        if let Some(aliases) = logical_aliases.get(test_path) {
                            for alias in aliases {
                                queue.push_back((alias.clone(), ext.clone()));
                            }
                        }
                    }
                }
                let (incs, unresolved, _) =
                    inline::extract_include_paths(src, &extra_include_names);
                if unresolved {
                    return Err(format!(
                        "{test_path}: test file contains an unresolvable `include!(...)` that cannot be verified on base (E0583); use a literal path"
                    )
                    .into());
                }
                for inc in incs {
                    inc_queue.push_back((test_path.to_owned(), inc.clone()));
                    if let Some(aliases) = logical_aliases.get(test_path) {
                        for alias in aliases {
                            inc_queue.push_back((alias.clone(), inc.clone()));
                        }
                    }
                }
            }
        }

        let enqueue_neg_children = |logical: &str,
                                    target: &str,
                                    caller_file: &str,
                                    queue: &mut std::collections::VecDeque<(
            String,
            inline::ExternalModChange,
        )>,
                                    inc_queue: &mut std::collections::VecDeque<(
            String,
            String,
        )>|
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
                    inline::extract_include_paths(&src, &extra_include_names);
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
            }
            Ok(())
        };

        let check_links_and_dirs_on_base = |decl_file: &str,
                                            res: &tree::ResolvedPath|
         -> Result<()> {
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

        while !queue.is_empty() || !inc_queue.is_empty() {
            while let Some((decl_file, ext)) = queue.pop_front() {
                if ext.has_unresolved_path {
                    return Err(format!(
                        "{decl_file}: spliced `mod {};` uses a non-literal `#[path = ...]` attribute",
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
                        )?;
                    }
                }
            }
            while let Some((decl_file, inc)) = inc_queue.pop_front() {
                let dir = match decl_file.rsplit_once('/') {
                    Some((d, _)) => d,
                    None => "",
                };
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
                    )?;
                }
            }
        }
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
    Ok(Plan {
        base,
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
