//! Repository-wide Rust source discovery and cross-revision re-export diffing
//! for negative-run planning.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::{Result, cargo, git_bytes, inline, tree};

/// Result of transitively discovering all Rust source files in a revision.
pub(super) struct DiscoveredSources {
    pub(super) rust_sources: BTreeSet<String>,
    pub(super) logical_aliases: BTreeMap<String, Vec<String>>,
    pub(super) extra_include_names: BTreeSet<String>,
    pub(super) has_unresolved_include: bool,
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

/// Compare dangerous macro/attribute/include dispatch bindings between `base`
/// and `head`. Detects newly added/changed bindings (`head > base`) AND
/// removed shadowing bindings (`base > head`, e.g. deleting an explicit no-op
/// import that unshadows a glob-imported test generator), expands through
/// unchanged downstream aliases/wrappers (including module prefixes), and scans
/// ALL Rust sources in `head`.
pub(super) fn check_newly_dangerous_reexports(
    repo: &Path,
    base: &str,
    head: &str,
    head_tree: &tree::TreeIndex,
    head_rust_sources: &BTreeSet<String>,
    head_logical_aliases: &BTreeMap<String, Vec<String>>,
    extra_include_names: &BTreeSet<String>,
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
            head_scan.ingest_file(rel, logical, src, extra_include_names, head_tree);
        }
    }
    let head_bindings = head_scan.dangerous_scoped_bindings();
    if head_bindings.is_empty() {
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
                &base_tree,
            );
        }
    }
    let base_bindings = base_scan.dangerous_scoped_bindings();
    let mut newly_dangerous: BTreeSet<String> = head_bindings
        .iter()
        .filter(|(k, head_count)| {
            let base_count = base_bindings.get(*k).copied().unwrap_or(0);
            **head_count > base_count
        })
        .map(|((_, _, _, _, name), _)| name.clone())
        .collect();
    // Also detect removed shadowing bindings (`base > head`) that can expose an
    // existing glob-imported or exported test generator on `head`.
    for (k, base_count) in &base_bindings {
        let head_count = head_bindings.get(k).copied().unwrap_or(0);
        if *base_count > head_count {
            newly_dangerous.insert(k.4.clone());
        }
    }
    if newly_dangerous.is_empty() {
        return Ok(());
    }
    head_scan.expand_newly_dangerous(&mut newly_dangerous);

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
                "{rel}: caller references a macro or attribute re-exported or unshadowed to a test/include generator by this change; move tests into a dedicated test file"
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
    let mut logical_aliases: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut has_unresolved_include = false;

    for rel in tree_idx.all_paths() {
        if rel.ends_with(".rs") {
            if let Some(res) = tree_idx.resolve_with_links(rel)? {
                record_alias(&mut logical_aliases, &res.target, &res.logical);
                discovered.insert(res.target);
            }
        } else if rel == "Cargo.toml" || rel.ends_with("/Cargo.toml") {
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
                if let Some(res) = tree_idx.resolve_with_links(&raw)? {
                    record_alias(&mut logical_aliases, &res.target, &res.logical);
                    discovered.insert(res.target);
                }
            }
        }
    }

    let mut extra_include_names: BTreeSet<String> = BTreeSet::new();
    let empty_names = BTreeSet::new();
    loop {
        let mut scan = inline::RepoScan::default();
        for rel in &discovered {
            let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{rev}:{rel}")]) else {
                continue;
            };
            if let Ok(src) = std::str::from_utf8(&bytes) {
                let logical = logical_aliases.get(rel).map(Vec::as_slice).unwrap_or(&[]);
                scan.ingest_file(rel, logical, src, &empty_names, tree_idx);
            }
        }
        let next_names = scan.include_dispatch_names();
        let names_grew = next_names != extra_include_names;
        extra_include_names = next_names;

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
            if let Ok(exts) = inline::extract_external_mods(src) {
                for ext in exts {
                    for bp in &base_paths {
                        if let Ok(cands) = inline::external_mod_candidate_paths(bp, &ext) {
                            for cand in cands {
                                if let Some(res) = tree_idx.resolve_with_links(&cand)? {
                                    if record_alias(&mut logical_aliases, &res.target, &res.logical)
                                    {
                                        added_any = true;
                                    }
                                    if discovered.insert(res.target) {
                                        added_any = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let (inc_paths, unresolved, parse_ok) =
                inline::extract_include_paths(src, &extra_include_names);
            if unresolved || !parse_ok {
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
                        if discovered.insert(res.target) {
                            added_any = true;
                        }
                    }
                }
            }
        }
        if !added_any && !names_grew {
            break;
        }
    }

    Ok(DiscoveredSources {
        rust_sources: discovered,
        logical_aliases,
        extra_include_names,
        has_unresolved_include,
    })
}
