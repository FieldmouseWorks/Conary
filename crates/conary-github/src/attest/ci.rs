//! Git-only planning for the reusable attestation workflow. No candidate
//! hooks, filters or programs run while deriving the attested identities.
use std::process::{Command, Stdio};

mod inline;
pub mod removal;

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
    let ls_head = git(repo, &["ls-tree", "-r", "-z", "--name-only", head])?;
    let all_files: std::collections::BTreeSet<&str> =
        ls_head.split('\0').filter(|p| !p.is_empty()).collect();
    // Discover ALL Rust source files in `head` regardless of extension: every
    // `.rs` file plus any non-`.rs` target referenced via Cargo.toml `path =`,
    // `#[path = "..."]` module attributes, or `include!("...")`.
    let rust_sources = collect_rust_source_paths(repo, head, &all_files);

    let mut pending_inline = Vec::new();
    let mut inline_adds_tests = false;
    let mut has_non_test_change = false;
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
                for target in candidates {
                    if ext.is_pure_repath && pure_moved_targets.contains(target.as_str()) {
                        continue;
                    }
                    if !all_files.contains(target.as_str()) || !visited.insert(target.clone()) {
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
                    repo_scan.ingest_file(rel, src);
                }
            }
            if let Some(why) = repo_scan.check(&needed_macros, &needed_attrs) {
                return Err(format!("{why}; move tests into a dedicated test file").into());
            }
        }
    }

    if has_non_test_change && !(adds_tests(&changes) || inline_adds_tests) {
        check_cargo_and_config_manifests(repo, &all)?;
    }

    if !(adds_tests(&changes) || inline_adds_tests) || !has_non_test_change {
        return Ok(Plan {
            base,
            tree: None,
            tests: vec![],
            judging: None,
        });
    }

    // Refuse splicing a newly declared `#[cfg(test)] mod helper;` when its
    // target file was added as a non-test file (present in `head` but neither
    // in `base` nor copied into the negative tree via `changes`), which would
    // fail compilation with `E0583` before any test executes.
    if !pending_inline.is_empty() && !changed_external_mods.is_empty() {
        let spliced_paths: std::collections::BTreeSet<&str> = pending_inline
            .iter()
            .map(|p| p.change.path.as_str())
            .collect();
        let ls_base = git(repo, &["ls-tree", "-r", "-z", "--name-only", &base])?;
        let base_files: std::collections::BTreeSet<&str> =
            ls_base.split('\0').filter(|p| !p.is_empty()).collect();
        let copied_test_paths: std::collections::BTreeSet<&str> = changes
            .iter()
            .filter(|c| !c.deletes)
            .map(|c| c.path.as_str())
            .collect();
        for (decl_file, ext) in &changed_external_mods {
            if !ext.is_test_only || !spliced_paths.contains(decl_file.as_str()) {
                continue;
            }
            if ext.has_unresolved_path {
                return Err(format!(
                    "{decl_file}: spliced `mod {};` uses a non-literal `#[path = ...]` attribute",
                    ext.name
                )
                .into());
            }
            for target in inline::external_mod_candidate_paths(decl_file, ext)? {
                if all_files.contains(target.as_str())
                    && !base_files.contains(target.as_str())
                    && !copied_test_paths.contains(target.as_str())
                {
                    return Err(format!(
                        "{decl_file}: spliced `mod {};` references added non-test file `{target}` which is absent on base and would fail compilation (E0583); place test modules under a dedicated test path",
                        ext.name
                    )
                    .into());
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

/// Transitively discover every Rust source file in `head`, including non-`.rs`
/// files referenced by `Cargo.toml` target `path = "..."`, `#[path = "..."]`
/// module declarations, or `include!("...")`.
fn collect_rust_source_paths(
    repo: &std::path::Path,
    head: &str,
    all_files: &std::collections::BTreeSet<&str>,
) -> std::collections::BTreeSet<String> {
    let mut discovered: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();

    for &rel in all_files {
        if rel.ends_with(".rs") && discovered.insert(rel.to_owned()) {
            queue.push_back(rel.to_owned());
        } else if rel == "Cargo.toml" || rel.ends_with("/Cargo.toml") {
            let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{head}:{rel}")]) else {
                continue;
            };
            let Ok(toml_src) = std::str::from_utf8(&bytes) else {
                continue;
            };
            let manifest_dir = match rel.rsplit_once('/') {
                Some((d, _)) => d,
                None => "",
            };
            for target_path in extract_cargo_target_paths(toml_src) {
                let raw = if manifest_dir.is_empty() {
                    target_path
                } else {
                    format!("{manifest_dir}/{target_path}")
                };
                if let Some(norm) = inline::normalize_rel_path(&raw)
                    && all_files.contains(norm.as_str())
                    && discovered.insert(norm.clone())
                {
                    queue.push_back(norm);
                }
            }
        }
    }

    while let Some(rel) = queue.pop_front() {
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
                        if all_files.contains(cand.as_str()) && discovered.insert(cand.clone()) {
                            queue.push_back(cand);
                        }
                    }
                }
            }
        }
        let base_dir = match rel.rsplit_once('/') {
            Some((d, _)) => d,
            None => "",
        };
        for inc in inline::extract_include_paths(src) {
            let raw = if base_dir.is_empty() {
                inc
            } else {
                format!("{base_dir}/{inc}")
            };
            if let Some(norm) = inline::normalize_rel_path(&raw)
                && all_files.contains(norm.as_str())
                && discovered.insert(norm.clone())
            {
                queue.push_back(norm);
            }
        }
    }

    discovered
}

/// Extract quoted `path = "..."` values from `Cargo.toml` target sections
/// (`[lib]`, `[[bin]]`, `[[test]]`, `[[bench]]`, `[[example]]`, or `build =`).
fn extract_cargo_target_paths(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in src.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Match both standalone `path = "..."` and inline `{ path = "..." }`.
        for key in ["path", "build"] {
            let mut rest = trimmed;
            while let Some(pos) = rest.find(key) {
                let before_ok = pos == 0
                    || !rest.as_bytes()[pos - 1].is_ascii_alphanumeric()
                        && rest.as_bytes()[pos - 1] != b'_'
                        && rest.as_bytes()[pos - 1] != b'-';
                rest = &rest[pos + key.len()..];
                if !before_ok {
                    continue;
                }
                let after = rest.trim_start();
                let Some(after_eq) = after.strip_prefix('=') else {
                    continue;
                };
                let val = after_eq.trim_start();
                if let Some(quoted) = val.strip_prefix('"')
                    && let Some(end) = quoted.find('"')
                {
                    let p = &quoted[..end];
                    if !p.is_empty() {
                        out.push(p.to_owned());
                    }
                } else if let Some(quoted) = val.strip_prefix('\'')
                    && let Some(end) = quoted.find('\'')
                {
                    let p = &quoted[..end];
                    if !p.is_empty() {
                        out.push(p.to_owned());
                    }
                }
            }
        }
    }
    out
}

/// Fail closed when a PR with production edits (and otherwise no negative run)
/// adds, modifies, or deletes `.cargo/config*` or `build.rs`, or changes
/// `Cargo.toml` outside pure non-activating dependency/metadata entries.
fn check_cargo_and_config_manifests(repo: &std::path::Path, all: &[removal::Change]) -> Result<()> {
    for a in all {
        let is_cargo_config = a.path == ".cargo/config.toml"
            || a.path == ".cargo/config"
            || a.path.ends_with("/.cargo/config.toml")
            || a.path.ends_with("/.cargo/config");
        if is_cargo_config {
            return Err(format!(
                "{}: Cargo config changes (including deletions) can activate `#[cfg]` tests without negative verification",
                a.path
            )
            .into());
        }
        let is_build_rs = a.path == "build.rs" || a.path.ends_with("/build.rs");
        if is_build_rs {
            return Err(format!(
                "{}: build script changes can emit `cargo::rustc-cfg` and activate tests without negative verification",
                a.path
            )
            .into());
        }
        if a.deletes {
            continue;
        }
        let is_manifest = a.path == "Cargo.toml" || a.path.ends_with("/Cargo.toml");
        if !is_manifest {
            continue;
        }
        if a.added {
            return Err(format!(
                "{}: added Cargo manifest can declare `[[test]]` targets or features without negative verification",
                a.path
            )
            .into());
        }
        let base_bytes = git_bytes(repo, &["cat-file", "blob", &a.was_id])?;
        let head_bytes = git_bytes(repo, &["cat-file", "blob", &a.id])?;
        let (Ok(base_src), Ok(head_src)) = (
            std::str::from_utf8(&base_bytes),
            std::str::from_utf8(&head_bytes),
        ) else {
            return Err(format!("{}: non-UTF-8 Cargo manifest", a.path).into());
        };
        if cargo_manifest_may_activate_tests(base_src, head_src) {
            return Err(format!(
                "{}: Cargo manifest changes outside pure dependency/metadata entries can activate tests (`[[test]]`, `[features]`, `[profile.*]`, `path`, `test`, workspace members) without negative verification",
                a.path
            )
            .into());
        }
    }
    Ok(())
}

/// Conservative allowlist diff for `Cargo.toml`: returns `true` (potentially
/// test-activating) unless EVERY non-comment entry outside the strict
/// non-activating allowlist is identical between `base` and `head`.
fn cargo_manifest_may_activate_tests(base: &str, head: &str) -> bool {
    let extract_sensitive = |src: &str| -> Vec<(String, String)> {
        let mut section = String::new();
        let mut sensitive = Vec::new();
        let mut in_multiline = false;
        for raw in src.lines() {
            let trimmed = raw.trim();
            if in_multiline {
                sensitive.push((section.clone(), trimmed.to_owned()));
                if trimmed.contains("\"\"\"") || trimmed.contains("'''") {
                    in_multiline = false;
                }
                continue;
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed.contains("\"\"\"") || trimmed.contains("'''") {
                in_multiline = true;
                sensitive.push((section.clone(), trimmed.to_owned()));
                continue;
            }
            if trimmed.starts_with('[') && !trimmed.starts_with("[[") {
                if let Some(end) = trimmed.find(']') {
                    section = trimmed[1..end].trim().to_owned();
                } else {
                    sensitive.push((section.clone(), trimmed.to_owned()));
                }
                continue;
            }
            if trimmed.starts_with("[[") {
                if let Some(end) = trimmed.find("]]") {
                    section = format!("[[{}]]", trimmed[2..end].trim());
                }
                sensitive.push((section.clone(), trimmed.to_owned()));
                continue;
            }
            let safe_dep_section = matches!(
                section.as_str(),
                "dependencies"
                    | "dev-dependencies"
                    | "build-dependencies"
                    | "workspace.dependencies"
            );
            let safe_lint = matches!(section.as_str(), "lints" | "workspace.lints")
                || section.starts_with("lints.")
                || section.starts_with("workspace.lints.");
            let safe_pkg_meta = matches!(section.as_str(), "package" | "workspace.package")
                && trimmed.split_once('=').is_some_and(|(k, _)| {
                    matches!(
                        k.trim(),
                        "version"
                            | "description"
                            | "authors"
                            | "license"
                            | "license-file"
                            | "edition"
                            | "rust-version"
                            | "repository"
                            | "homepage"
                            | "documentation"
                            | "readme"
                            | "keywords"
                            | "categories"
                            | "publish"
                    )
                });
            // Even inside dependency tables, lines mentioning `features`,
            // `default-features`, `optional`, or `path` can enable features on
            // a workspace member and activate conditional tests.
            let is_safe = safe_lint
                || safe_pkg_meta
                || (safe_dep_section
                    && !trimmed.contains("features")
                    && !trimmed.contains("path")
                    && !trimmed.contains("optional"));
            if !is_safe {
                sensitive.push((section.clone(), trimmed.to_owned()));
            }
        }
        sensitive
    };
    extract_sensitive(base) != extract_sensitive(head)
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
