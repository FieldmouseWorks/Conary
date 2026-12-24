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
        if a.added && a.path.ends_with(".rs") {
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
        if !a.deletes && !a.added && a.path.ends_with(".rs") {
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
    // 1. Transitive cross-file test/cfg alias closure and reachable
    //    test-generating macro call graph across `.rs` files in `head`.
    // 2. Transitive external `mod name;` activation check (including newly
    //    added files, nested child modules, `#[cfg_attr(..., path = "...")]`,
    //    `..` paths, and comment-only edited targets) when the PR would
    //    otherwise claim `none`.
    let check_external =
        !changed_external_mods.is_empty() && !(adds_tests(&changes) || inline_adds_tests);
    if !needed_macros.is_empty() || !needed_attrs.is_empty() || check_external {
        let ls = git(repo, &["ls-tree", "-r", "-z", "--name-only", head])?;
        let rs_files: std::collections::BTreeSet<&str> =
            ls.split('\0').filter(|p| p.ends_with(".rs")).collect();

        if !needed_macros.is_empty() || !needed_attrs.is_empty() {
            let mut repo_scan = inline::RepoScan::default();
            for &rel in &rs_files {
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
                changed_external_mods.into_iter().collect();

            while let Some((decl_file, ext)) = queue.pop_front() {
                if ext.has_unresolved_path {
                    return Err(format!(
                        "{decl_file}: changed `mod {};` uses a non-literal `#[path = ...]` attribute that cannot be resolved statically",
                        ext.name
                    )
                    .into());
                }
                let candidates = external_mod_candidate_paths(&decl_file, &ext)?;
                for target in candidates {
                    if ext.is_pure_repath && pure_moved_targets.contains(target.as_str()) {
                        continue;
                    }
                    if !rs_files.contains(target.as_str()) || !visited.insert(target.clone()) {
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
                    let has_tests = match inline::scan_added(src) {
                        Ok(s) => s.has_inline_tests,
                        Err(_) => true,
                    };
                    if has_tests {
                        return Err(format!(
                            "{decl_file}: changed `mod {};` declaration activates file `{target}` containing tests without negative verification",
                            ext.name
                        )
                        .into());
                    }
                    // Walk transitive child `mod ...;` declarations inside `target`.
                    if let Ok(children) = inline::extract_external_mods(src) {
                        for child in children {
                            queue.push_back((target.clone(), child));
                        }
                    }
                }
            }
        }
    }

    if !(adds_tests(&changes) || inline_adds_tests) || !has_non_test_change {
        return Ok(Plan {
            base,
            tree: None,
            tests: vec![],
            judging: None,
        });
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

/// Normalize `.` and `..` segments in a repository-relative POSIX path so
/// `#[path = "../cases.rs"]` resolves cleanly to its git tree path.
fn normalize_rel_path(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// Compute candidate `.rs` paths that an external `mod name;` declaration
/// inside `decl_file` can resolve to under Rust's module path rules (including
/// `#[path = "..."]`, `#[cfg_attr(..., path = "...")]`, and `..` segments).
fn external_mod_candidate_paths(
    decl_file: &str,
    ext: &inline::ExternalModChange,
) -> Result<Vec<String>> {
    let base_dir = match decl_file.rsplit_once('/') {
        Some((dir, _)) => dir.to_owned(),
        None => String::new(),
    };
    let file_name = decl_file.rsplit('/').next().unwrap_or(decl_file);
    let stem = file_name.strip_suffix(".rs").unwrap_or(file_name);
    let is_mod_root = matches!(stem, "lib" | "main" | "mod");

    let join = |prefix: &str, sub: &str| -> Option<String> {
        let raw = if prefix.is_empty() {
            sub.to_owned()
        } else {
            format!("{prefix}/{sub}")
        };
        normalize_rel_path(&raw)
    };

    let mut dirs = Vec::new();
    if is_mod_root {
        let mut cur = base_dir.clone();
        for seg in &ext.scope {
            cur = join(&cur, seg).unwrap_or_default();
        }
        dirs.push(cur);
    } else {
        let mut cur = join(&base_dir, stem).unwrap_or_default();
        for seg in &ext.scope {
            cur = join(&cur, seg).unwrap_or_default();
        }
        dirs.push(cur);
        if ext.scope.is_empty() {
            dirs.push(base_dir.clone());
        }
    }

    let mut out = Vec::new();
    if !ext.path_attrs.is_empty() {
        for custom in &ext.path_attrs {
            let mut resolved_any = false;
            for d in &dirs {
                if let Some(p) = join(d, custom) {
                    out.push(p);
                    resolved_any = true;
                }
            }
            if let Some(p) = join(&base_dir, custom) {
                out.push(p);
                resolved_any = true;
            }
            if !resolved_any {
                return Err(format!(
                    "{decl_file}: changed `mod {};` has `#[path = \"{custom}\"]` outside repository root",
                    ext.name
                )
                .into());
            }
        }
    }
    // Always include default module-name candidates too when `#[cfg_attr(..., path = ...)]`
    // is conditional so both branches are checked.
    for d in &dirs {
        if let Some(p) = join(d, &format!("{}.rs", ext.name)) {
            out.push(p);
        }
        if let Some(p) = join(d, &format!("{}/mod.rs", ext.name)) {
            out.push(p);
        }
    }
    Ok(out)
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
