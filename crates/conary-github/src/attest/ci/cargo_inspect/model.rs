//! Data model for compiler-backed Cargo/Rust tree snapshots and verification
//! summaries.
use std::collections::{BTreeMap, BTreeSet};

use super::parse::doctest_display_key;

/// Unique compiler-observed Cargo target identity.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TargetKey {
    pub manifest_rel: String,
    pub kind: Vec<String>,
    pub name: String,
}

/// Unique package-qualified doctest target identity (distinguishes distinct
/// packages that share the same `[lib] name = "..."`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DocTargetKey {
    pub manifest_rel: String,
    pub crate_name: String,
}

/// Per-target runtime test expectation used by `cn attest judge-negative` to
/// enforce target-qualified execution coverage, blob-hash binding, and failure
/// attribution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetExpectation {
    pub crate_name: String,
    /// Lexical repo-relative `src_path` (e.g. `tests/it.rs` even when symlinked).
    pub src_rel: String,
    /// Canonical repo-relative `src_path` (e.g. `support.rs` when `tests/it.rs` is a symlink).
    pub canon_src_rel: String,
    /// Lexical workspace-relative `src_path`.
    pub ws_src_rel: String,
    /// BLAKE3 digest of `src_path` in this exact git tree.
    pub src_hash: String,
    /// BLAKE3 digest of `Cargo.toml` for this target in this exact git tree.
    pub manifest_hash: String,
    pub is_harness_false: bool,
    pub active_tests: BTreeSet<String>,
    pub ignored_tests: BTreeSet<String>,
}

/// Per-package doctest expectation used by `cn attest judge-negative`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocTargetExpectation {
    pub src_rel: String,
    pub ws_src_rel: String,
    pub src_hash: String,
    pub manifest_hash: String,
    pub active_doctests: BTreeMap<String, usize>,
    pub ignored_count: usize,
}

/// Summary returned after compiler-backed verification succeeds, used by
/// `cn attest judge-negative` to cross-check live test execution identities,
/// compile configurations, exact tree blob hashes, and coverage on `base_tree`,
/// deletion controls, `negative`, and `head_tree`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CargoVerification {
    pub base_targets: BTreeMap<TargetKey, TargetExpectation>,
    pub neg_targets: BTreeMap<TargetKey, TargetExpectation>,
    pub head_targets: BTreeMap<TargetKey, TargetExpectation>,
    pub base_doctests: BTreeMap<DocTargetKey, DocTargetExpectation>,
    pub neg_doctests: BTreeMap<DocTargetKey, DocTargetExpectation>,
    pub head_doctests: BTreeMap<DocTargetKey, DocTargetExpectation>,
    /// Exact BLAKE3 hashes of compiled workspace sources and manifests on each
    /// tree (detects `wrongtree` even on non-test targets).
    pub base_prod_hashes: BTreeMap<String, String>,
    pub neg_prod_hashes: BTreeMap<String, String>,
    pub head_prod_hashes: BTreeMap<String, String>,
    /// Expected multiset of active (non-ignored) test names on `base_tree`.
    pub base_active_tests: BTreeMap<String, usize>,
    /// Expected multiset of active (non-ignored) test names on `head_tree`.
    pub head_active_tests: BTreeMap<String, usize>,
    /// Expected multiset of active (non-ignored) test names on `negative`.
    pub neg_active_tests: BTreeMap<String, usize>,
    /// Whether any `harness = false` test target was added or modified.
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
    pub(super) prod_inputs: BTreeSet<String>,
    pub(super) prod_input_dirs: BTreeSet<String>,
    pub(super) target_prod_inputs: BTreeMap<TargetKey, BTreeSet<String>>,
    pub(super) build_script_outputs: BTreeMap<String, String>,
    pub(super) test_inputs: BTreeSet<String>,
    pub(super) target_src_paths: BTreeMap<TargetKey, String>,
    pub(super) target_canon_src_paths: BTreeMap<TargetKey, String>,
    pub(super) target_ws_src_paths: BTreeMap<TargetKey, String>,
    pub(super) target_src_hashes: BTreeMap<TargetKey, String>,
    pub(super) target_manifest_hashes: BTreeMap<TargetKey, String>,
    pub(super) compiled_file_hashes: BTreeMap<String, String>,
    pub(super) tests: BTreeSet<(TargetKey, String)>,
    pub(super) ignored_tests: BTreeSet<(TargetKey, String)>,
    pub(super) doctests: BTreeMap<(DocTargetKey, String, String), usize>,
    pub(super) ignored_doctests: BTreeMap<(DocTargetKey, String, String), usize>,
    pub(super) doctest_target_meta: BTreeMap<DocTargetKey, (String, String, String, String)>,
    pub(super) doctest_files: BTreeSet<String>,
    pub(super) doctest_files_by_target: BTreeMap<DocTargetKey, BTreeSet<String>>,
    pub(super) doc_file_sources: BTreeMap<String, String>,
    pub(super) harness_false: BTreeMap<TargetKey, BTreeSet<String>>,
    pub(super) harness_false_mir: BTreeMap<TargetKey, BTreeMap<String, String>>,
    pub(super) prod_mir: BTreeMap<(TargetKey, String), String>,
    pub(super) test_only_mir: BTreeMap<(TargetKey, String), String>,
    pub(super) test_compile_configs: BTreeSet<String>,
}

impl TreeSnapshot {
    pub(super) fn is_prod_input(&self, rel: &str) -> bool {
        if self.prod_inputs.contains(rel) {
            return true;
        }
        self.prod_input_dirs
            .iter()
            .any(|dir| dir.is_empty() || rel == dir || rel.starts_with(&format!("{dir}/")))
    }

    pub(super) fn active_doctest_counts(&self) -> BTreeMap<(DocTargetKey, String, String), usize> {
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

    /// Extract per-target expectations from this snapshot (used for `base`,
    /// `head`, `negative`, and deletion control trees).
    pub fn target_expectations(&self) -> BTreeMap<TargetKey, TargetExpectation> {
        let mut out = BTreeMap::new();
        for (key, src_rel) in &self.target_src_paths {
            let ws_src_rel = self
                .target_ws_src_paths
                .get(key)
                .cloned()
                .unwrap_or_else(|| src_rel.clone());
            let canon_src_rel = self
                .target_canon_src_paths
                .get(key)
                .cloned()
                .unwrap_or_else(|| src_rel.clone());
            let src_hash = self.target_src_hashes.get(key).cloned().unwrap_or_default();
            let manifest_hash = self
                .target_manifest_hashes
                .get(key)
                .cloned()
                .unwrap_or_default();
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
                    canon_src_rel,
                    ws_src_rel,
                    src_hash,
                    manifest_hash,
                    is_harness_false,
                    active_tests,
                    ignored_tests,
                },
            );
        }
        out
    }

    /// Extract per-package doctest expectations from this snapshot.
    pub fn doctest_expectations(&self) -> BTreeMap<DocTargetKey, DocTargetExpectation> {
        let mut by_target: BTreeMap<DocTargetKey, DocTargetExpectation> = BTreeMap::new();
        for (key, (src_rel, ws_src_rel, src_hash, manifest_hash)) in &self.doctest_target_meta {
            by_target.insert(
                key.clone(),
                DocTargetExpectation {
                    src_rel: src_rel.clone(),
                    ws_src_rel: ws_src_rel.clone(),
                    src_hash: src_hash.clone(),
                    manifest_hash: manifest_hash.clone(),
                    active_doctests: BTreeMap::new(),
                    ignored_count: 0,
                },
            );
        }
        for ((key, ws_file, item), active) in self.active_doctest_counts() {
            let entry = by_target
                .entry(key)
                .or_insert_with(|| DocTargetExpectation {
                    src_rel: String::new(),
                    ws_src_rel: String::new(),
                    src_hash: String::new(),
                    manifest_hash: String::new(),
                    active_doctests: BTreeMap::new(),
                    ignored_count: 0,
                });
            let disp = doctest_display_key(&ws_file, &item);
            *entry.active_doctests.entry(disp).or_insert(0) += active;
        }
        for ((key, _, _), &ign) in &self.ignored_doctests {
            if let Some(entry) = by_target.get_mut(key) {
                entry.ignored_count += ign;
            }
        }
        by_target
    }

    /// Workspace `rustc` configuration signatures logged during test build.
    pub fn test_compile_configs(&self) -> &BTreeSet<String> {
        &self.test_compile_configs
    }

    /// Compiled workspace source & manifest BLAKE3 hashes for this tree.
    pub fn compiled_file_hashes(&self) -> &BTreeMap<String, String> {
        &self.compiled_file_hashes
    }

    pub(super) fn active_test_multiset(&self) -> BTreeMap<String, usize> {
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
