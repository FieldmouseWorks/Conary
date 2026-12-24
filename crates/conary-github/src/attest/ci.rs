//! Git-only planning for the reusable attestation workflow. No candidate
//! hooks, filters or programs run while deriving the attested identities.
use std::process::{Command, Stdio};

mod cargo;
mod inline;
pub mod removal;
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
    // `.rs` file plus any non-`.rs` target referenced via Cargo.toml `path =`,
    // `#[path = "..."]` module attributes, `include!("...")`, cross-file
    // `include` aliases, or `macro_rules!` wrappers around `include!`,
    // resolving tracked git symlinks.
    let (rust_sources, extra_include_names, has_unresolved_include) =
        collect_rust_source_paths(repo, head, &head_tree)?;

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
    // 1. Transitive external `mod name;` activation check FIRST (including
    //    newly added files, nested child modules, inline `#[path = "..."]`
    //    parents, non-`.rs` targets like `cases.inc`, `#[cfg_attr(..., path)]`,
    //    and comment-only edited targets) — merging each activated target's
    //    `item_macros` and `unknown_attrs` into the repo-wide scan below!
    // 2. Transitive cross-file test/cfg/include alias closure and reachable
    //    test-generating macro call graph across ALL discovered Rust sources.
    // 3. Cargo manifest (`Cargo.toml`), `.cargo/config*`, and `build.rs`
    //    test/feature/cfg activation guard when the PR would otherwise claim `none`.
    let check_external =
        !changed_external_mods.is_empty() && !(adds_tests(&changes) || inline_adds_tests);
    let mut extra_repo_files: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();

    if check_external || !needed_macros.is_empty() || !needed_attrs.is_empty() {
        if check_external {
            // Pure-moved test files (same mode + blob ID deleted elsewhere in
            // `changes`) are allowed ONLY when an existing external `mod`
            // merely updated its `#[path = ...]` without changing `#[cfg]`.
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
                changed_external_mods.iter().cloned().collect();

            while let Some((decl_file, ext)) = queue.pop_front() {
                if ext.has_unresolved_path {
                    return Err(format!(
                        "{decl_file}: changed `mod {};` uses a non-literal `#[path = ...]` attribute that cannot be resolved statically",
                        ext.name
                    )
                    .into());
                }
                let candidates = inline::external_mod_candidate_paths(&decl_file, &ext)?;
                for raw_target in candidates {
                    let Some(target) = head_tree.resolve(&raw_target)? else {
                        continue;
                    };
                    if ext.is_pure_repath && pure_moved_targets.contains(target.as_str()) {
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
                            "{decl_file}: changed `mod {};` declaration activates file `{target}` containing tests without negative verification",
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
                    // Walk transitive child `mod ...;` declarations inside `target`.
                    for child in scan.external_mods {
                        queue.push_back((target.clone(), child));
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
                    repo_scan.ingest_file(rel, src, &extra_include_names);
                }
            }
            if let Some(why) = repo_scan.check(&needed_macros, &needed_attrs) {
                return Err(format!("{why}; move tests into a dedicated test file").into());
            }
        }
    }

    if has_non_test_change && !(adds_tests(&changes) || inline_adds_tests) {
        if has_unresolved_include && has_non_rust_non_test_edit {
            return Err(
                "repository contains an unresolvable `include!(...)`, macro-wrapped include, or unparseable source alongside non-`.rs` edits that cannot be verified as test-free; use a literal include path or move tests into a dedicated test file".into(),
            );
        }
        // Detect changed macro/attribute re-exports (e.g. `pub use crate::noop
        // as make` -> `pub use crate::gen_test as make` or `std::include`) that
        // activate UNCHANGED callers elsewhere in the repository.
        check_newly_dangerous_reexports(repo, &base, head, &rust_sources, &extra_include_names)?;
        cargo::check_cargo_and_config_manifests(repo, &base, head, &extra_include_names, &all)?;
    }

    if !(adds_tests(&changes) || inline_adds_tests) || !has_non_test_change {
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
        let base_tree = tree::TreeIndex::load(repo, &base)?;
        let copied_test_paths: std::collections::BTreeSet<&str> = changes
            .iter()
            .filter(|c| !c.deletes)
            .map(|c| c.path.as_str())
            .collect();

        let mut visited: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut queue: std::collections::VecDeque<(String, inline::ExternalModChange)> =
            std::collections::VecDeque::new();
        let mut inc_queue: std::collections::VecDeque<(String, String)> =
            std::collections::VecDeque::new();

        for (decl_file, ext) in &changed_external_mods {
            if ext.is_test_only && spliced_by_path.contains_key(decl_file.as_str()) {
                queue.push_back((decl_file.clone(), ext.clone()));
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
                inc_queue.push_back((spliced_path.to_owned(), inc));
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
                        queue.push_back((test_path.to_owned(), ext));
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
                    inc_queue.push_back((test_path.to_owned(), inc));
                }
            }
        }

        let enqueue_neg_children = |target: &str,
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
                if let Ok(children) = inline::extract_external_mods(&src) {
                    for child in children {
                        queue.push_back((target.to_owned(), child.clone()));
                        if caller_file != target {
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
                    inc_queue.push_back((target.to_owned(), inc));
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
                    let Some(target) = head_tree.resolve(&raw_target)? else {
                        continue;
                    };
                    if !base_tree.files.contains(target.as_str())
                        && !copied_test_paths.contains(target.as_str())
                    {
                        return Err(format!(
                            "{decl_file}: spliced `mod {};` transitively references added non-test file `{target}` which is absent on base and would fail compilation (E0583); place test helpers under a dedicated test path",
                            ext.name
                        )
                        .into());
                    }
                    if visited.insert(target.clone()) {
                        enqueue_neg_children(&target, &target, &mut queue, &mut inc_queue)?;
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
                let Some(norm) = inline::normalize_rel_path(&raw) else {
                    continue;
                };
                let Some(target) = head_tree.resolve(&norm)? else {
                    continue;
                };
                if !base_tree.files.contains(target.as_str())
                    && !copied_test_paths.contains(target.as_str())
                {
                    return Err(format!(
                        "{decl_file}: spliced `include!` transitively references added non-test file `{target}` which is absent on base and would fail compilation (E0583); place test helpers under a dedicated test path"
                    )
                    .into());
                }
                if visited.insert(target.clone()) {
                    enqueue_neg_children(&target, &decl_file, &mut queue, &mut inc_queue)?;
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

/// Compare dangerous macro/attribute/include dispatch names between `base` and
/// `head`. If this PR introduces a newly dangerous alias or re-export (e.g.
/// changing `pub use crate::noop as make` to `pub use crate::gen_test as make`
/// or `std::include as load`), scan ALL Rust sources in `head` (including
/// unchanged files) so an unchanged caller like `alias::make!()` cannot
/// silently activate tests without negative verification.
fn check_newly_dangerous_reexports(
    repo: &std::path::Path,
    base: &str,
    head: &str,
    head_rust_sources: &std::collections::BTreeSet<String>,
    extra_include_names: &std::collections::BTreeSet<String>,
) -> Result<()> {
    let mut head_scan = inline::RepoScan::default();
    for rel in head_rust_sources {
        let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{head}:{rel}")]) else {
            continue;
        };
        if let Ok(src) = std::str::from_utf8(&bytes) {
            head_scan.ingest_file(rel, src, extra_include_names);
        }
    }
    let head_bindings = head_scan.dangerous_scoped_bindings();
    if head_bindings.is_empty() {
        return Ok(());
    }

    let base_tree = tree::TreeIndex::load(repo, base)?;
    let (base_rust_sources, base_extra_inc, _) = collect_rust_source_paths(repo, base, &base_tree)?;
    let mut base_scan = inline::RepoScan::default();
    for rel in &base_rust_sources {
        let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{base}:{rel}")]) else {
            continue;
        };
        if let Ok(src) = std::str::from_utf8(&bytes) {
            base_scan.ingest_file(rel, src, &base_extra_inc);
        }
    }
    let base_bindings = base_scan.dangerous_scoped_bindings();
    let newly_dangerous: std::collections::BTreeSet<String> = head_bindings
        .iter()
        .filter(|(k, head_count)| {
            let base_count = base_bindings.get(*k).copied().unwrap_or(0);
            **head_count > base_count
        })
        .map(|((_, _, name), _)| name.clone())
        .collect();
    if newly_dangerous.is_empty() {
        return Ok(());
    }

    for rel in head_rust_sources {
        let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{head}:{rel}")]) else {
            continue;
        };
        let Ok(src) = std::str::from_utf8(&bytes) else {
            return Err(format!(
                "{rel}: non-UTF-8 Rust source alongside changed dangerous re-export"
            )
            .into());
        };
        if inline::file_mentions_macro_or_attr(src, &newly_dangerous) {
            return Err(format!(
                "{rel}: caller references a macro or attribute re-exported to a test/include generator by this change; move tests into a dedicated test file"
            )
            .into());
        }
    }
    Ok(())
}

/// Transitively discover every Rust source file in `head`, including non-`.rs`
/// files referenced by `Cargo.toml` target `path = "..."`, `#[path = "..."]`
/// module declarations, `include!("...")`, cross-file `include` aliases, or
/// `macro_rules!` wrappers around `include!`, returning `(rust_sources,
/// extra_include_names, has_unresolved_include)`.
type DiscoveredRustSources = (
    std::collections::BTreeSet<String>,
    std::collections::BTreeSet<String>,
    bool,
);

fn collect_rust_source_paths(
    repo: &std::path::Path,
    head: &str,
    tree_idx: &tree::TreeIndex,
) -> Result<DiscoveredRustSources> {
    let mut discovered: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut has_unresolved_include = false;

    for rel in &tree_idx.files {
        if rel.ends_with(".rs") {
            discovered.insert(rel.clone());
        } else if rel == "Cargo.toml" || rel.ends_with("/Cargo.toml") {
            let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{head}:{rel}")]) else {
                continue;
            };
            let Ok(toml_src) = std::str::from_utf8(&bytes) else {
                has_unresolved_include = true;
                continue;
            };
            let manifest_dir = match rel.rsplit_once('/') {
                Some((d, _)) => d,
                None => "",
            };
            let (target_paths, _, ok) = cargo::extract_cargo_paths(toml_src);
            if !ok {
                has_unresolved_include = true;
            }
            for target_path in target_paths {
                let raw = if manifest_dir.is_empty() {
                    target_path
                } else {
                    format!("{manifest_dir}/{target_path}")
                };
                if let Some(norm) = inline::normalize_rel_path(&raw)
                    && let Some(resolved) = tree_idx.resolve(&norm)?
                {
                    discovered.insert(resolved);
                }
            }
        }
    }

    // Fixed-point loop: collect cross-file `include` aliases and `macro_rules!`
    // wrappers around `include!`, then expand `mod` and `include` edges (across
    // tracked git symlinks) until no new Rust source files or dispatch names appear.
    let mut extra_include_names: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let empty_names = std::collections::BTreeSet::new();
    loop {
        let mut scan = inline::RepoScan::default();
        for rel in &discovered {
            let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{head}:{rel}")]) else {
                continue;
            };
            if let Ok(src) = std::str::from_utf8(&bytes) {
                scan.ingest_file(rel, src, &empty_names);
            }
        }
        let next_names = scan.include_dispatch_names();
        let names_grew = next_names != extra_include_names;
        extra_include_names = next_names;

        let mut added_any = false;
        let snapshot: Vec<String> = discovered.iter().cloned().collect();
        for rel in snapshot {
            let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{head}:{rel}")]) else {
                continue;
            };
            let Ok(src) = std::str::from_utf8(&bytes) else {
                continue;
            };
            if let Ok(exts) = inline::extract_external_mods(src) {
                for ext in exts {
                    if let Ok(cands) = inline::external_mod_candidate_paths(&rel, &ext) {
                        for cand in cands {
                            if let Some(resolved) = tree_idx.resolve(&cand)?
                                && discovered.insert(resolved)
                            {
                                added_any = true;
                            }
                        }
                    }
                }
            }
            let base_dir = match rel.rsplit_once('/') {
                Some((d, _)) => d,
                None => "",
            };
            let (inc_paths, unresolved, parse_ok) =
                inline::extract_include_paths(src, &extra_include_names);
            if unresolved || !parse_ok {
                has_unresolved_include = true;
            }
            for inc in inc_paths {
                let raw = if base_dir.is_empty() {
                    inc
                } else {
                    format!("{base_dir}/{inc}")
                };
                if let Some(norm) = inline::normalize_rel_path(&raw)
                    && let Some(resolved) = tree_idx.resolve(&norm)?
                    && discovered.insert(resolved)
                {
                    added_any = true;
                }
            }
        }
        if !added_any && !names_grew {
            break;
        }
    }

    Ok((discovered, extra_include_names, has_unresolved_include))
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
