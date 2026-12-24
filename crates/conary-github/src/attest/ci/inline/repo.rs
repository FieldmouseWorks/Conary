//! Cross-file repository index for inline Rust negative planning.
//!
//! Resolves:
//! - Transitive `use ... as ...` test/cfg attribute aliases across `.rs` files
//! - Transitive test-generating `macro_rules!` call graphs, renamed macro
//!   imports (`use crate::make as build;`), and parent-to-child lexical macro
//!   inheritance (`src/lib.rs` -> `src/child.rs`, `src/foo/mod.rs` -> `src/foo/bar.rs`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use proc_macro2::TokenStream;
use syn::UseTree;
use syn::visit::{self, Visit};

use super::attrs::{
    collect_macro_callees, has_macro_export_attr, has_macro_use_attr, macro_def_may_emit_test_attr,
    unraw,
};
use super::util::{external_mod_candidate_paths, extract_include_paths, normalize_rel_path};
use super::{extract_external_mods, split_leading_prefix};

/// Repo-wide index of cross-file `use ... as ...` renames, `macro_rules!`
/// definitions, and explicit `mod` / `#[path = ...]` / `include!` edges
/// collected from source files in `head`.
#[derive(Default)]
pub(crate) struct RepoScan {
    renames: Vec<(String, Vec<String>, String, String)>, // (file, mod_scope, orig, alias)
    macros: Vec<RepoMacroDef>,
    has_macro_use: bool,
    has_unresolved_include: bool,
    imported_idents: BTreeSet<String>,
    mod_children: BTreeMap<String, BTreeSet<String>>,
}

struct RepoMacroDef {
    file: String,
    scope: Vec<String>,
    name: String,
    exported: bool,
    tokens: TokenStream,
    callees: BTreeSet<String>,
}

impl RepoScan {
    pub(crate) fn ingest_file(
        &mut self,
        rel_path: &str,
        src: &str,
        extra_include_names: &BTreeSet<String>,
    ) {
        let (_, _, clean) = split_leading_prefix(src);
        let Ok(file) = syn::parse_file(clean) else {
            return;
        };
        struct Collector<'a> {
            rel_path: &'a str,
            scope: Vec<String>,
            scan: &'a mut RepoScan,
        }
        impl<'ast> Visit<'ast> for Collector<'_> {
            fn visit_use_tree(&mut self, tree: &'ast UseTree) {
                match tree {
                    UseTree::Rename(r) => {
                        let orig = unraw(&r.ident);
                        let alias = unraw(&r.rename);
                        if alias != "_" {
                            self.scan.renames.push((
                                self.rel_path.to_owned(),
                                self.scope.clone(),
                                orig,
                                alias.clone(),
                            ));
                            self.scan.imported_idents.insert(alias);
                        }
                    }
                    UseTree::Name(n) => {
                        self.scan.imported_idents.insert(unraw(&n.ident));
                    }
                    _ => {}
                }
                visit::visit_use_tree(self, tree);
            }
            fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
                if has_macro_use_attr(&m.attrs) {
                    self.scan.has_macro_use = true;
                }
                if m.content.is_some() {
                    self.scope.push(unraw(&m.ident));
                    visit::visit_item_mod(self, m);
                    self.scope.pop();
                } else {
                    visit::visit_item_mod(self, m);
                }
            }
            fn visit_item_extern_crate(&mut self, ec: &'ast syn::ItemExternCrate) {
                if has_macro_use_attr(&ec.attrs) {
                    self.scan.has_macro_use = true;
                }
                visit::visit_item_extern_crate(self, ec);
            }
            fn visit_item_macro(&mut self, m: &'ast syn::ItemMacro) {
                if m.mac.path.is_ident("macro_rules")
                    && let Some(id) = &m.ident
                {
                    let name = unraw(id);
                    let exported = has_macro_export_attr(&m.attrs);
                    let mut callees = BTreeSet::new();
                    collect_macro_callees(&m.mac.tokens, &mut callees);
                    self.scan.macros.push(RepoMacroDef {
                        file: self.rel_path.to_owned(),
                        scope: self.scope.clone(),
                        name,
                        exported,
                        tokens: m.mac.tokens.clone(),
                        callees,
                    });
                }
                visit::visit_item_macro(self, m);
            }
        }
        let mut collector = Collector {
            rel_path,
            scope: Vec::new(),
            scan: self,
        };
        collector.visit_file(&file);

        // Record explicit `mod` / `#[path = ...]` parent->child edges so
        // parent-to-child lexical macro inheritance follows custom paths.
        if let Ok(exts) = extract_external_mods(src) {
            for ext in exts {
                if let Ok(cands) = external_mod_candidate_paths(rel_path, &ext) {
                    self.mod_children
                        .entry(rel_path.to_owned())
                        .or_default()
                        .extend(cands);
                }
            }
        }
        // Record bidirectional `include!("...")` lexical edges: macros defined
        // in an included file flow into the caller, AND macros defined in the
        // caller before `include!` flow into the included file.
        let (inc_paths, unresolved_inc, parse_ok) = extract_include_paths(src, extra_include_names);
        if unresolved_inc || !parse_ok {
            self.has_unresolved_include = true;
        }
        let base_dir = match rel_path.rsplit_once('/') {
            Some((d, _)) => d,
            None => "",
        };
        for inc in inc_paths {
            let raw = if base_dir.is_empty() {
                inc
            } else {
                format!("{base_dir}/{inc}")
            };
            if let Some(norm) = normalize_rel_path(&raw) {
                self.mod_children
                    .entry(norm.clone())
                    .or_default()
                    .insert(rel_path.to_owned());
                self.mod_children
                    .entry(rel_path.to_owned())
                    .or_default()
                    .insert(norm);
            }
        }
    }

    /// Return scoped multiset counts of `(file_path, mod_scope, binding_name)`
    /// for all derived test/cfg/include aliases and test/include-generating
    /// macros. Tracking both lexical module scope AND multiplicity ensures
    /// changing `mod b { pub use noop as make; }` -> `gen_test as make` is
    /// detected even when `mod a` in the same file already exported `make`.
    pub(crate) fn dangerous_scoped_bindings(
        &self,
    ) -> BTreeMap<(String, Vec<String>, String), usize> {
        let mut tainted: BTreeSet<String> = [
            "test",
            "cfg",
            "cfg_attr",
            "include",
            "wasm_bindgen_test",
            "rstest",
            "test_case",
            "quickcheck",
            "proptest",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let mut derived_aliases = BTreeSet::new();
        let mut rename_tainted = vec![false; self.renames.len()];
        loop {
            let mut changed = false;
            for (idx, (_, _, orig, alias)) in self.renames.iter().enumerate() {
                if tainted.contains(orig) {
                    if !rename_tainted[idx] {
                        rename_tainted[idx] = true;
                        changed = true;
                    }
                    if derived_aliases.insert(alias.clone()) {
                        changed = true;
                    }
                    if tainted.insert(alias.clone()) {
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        let mut test_gen = vec![false; self.macros.len()];
        let mut test_names = BTreeSet::new();
        for (idx, m) in self.macros.iter().enumerate() {
            if macro_def_may_emit_test_attr(&m.tokens, &derived_aliases) {
                test_gen[idx] = true;
                test_names.insert(m.name.clone());
            }
        }
        loop {
            let mut changed = false;
            for (idx, (_, _, orig, alias)) in self.renames.iter().enumerate() {
                if test_names.contains(orig) {
                    if !rename_tainted[idx] {
                        rename_tainted[idx] = true;
                        changed = true;
                    }
                    if test_names.insert(alias.clone()) {
                        changed = true;
                    }
                }
            }
            for (idx, m) in self.macros.iter().enumerate() {
                if !test_gen[idx] && m.callees.iter().any(|c| test_names.contains(c)) {
                    test_gen[idx] = true;
                    test_names.insert(m.name.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut out: BTreeMap<(String, Vec<String>, String), usize> = BTreeMap::new();
        for (idx, (file, scope, _, alias)) in self.renames.iter().enumerate() {
            if rename_tainted[idx] {
                *out.entry((file.clone(), scope.clone(), alias.clone()))
                    .or_insert(0) += 1;
            }
        }
        for (idx, m) in self.macros.iter().enumerate() {
            if test_gen[idx] {
                *out.entry((m.file.clone(), m.scope.clone(), m.name.clone()))
                    .or_insert(0) += 1;
            }
        }
        out
    }

    /// Collect all cross-file `include` alias names (`use std::include as load;`)
    /// and transitive `macro_rules!` wrapper names whose bodies invoke `include!`
    /// (for non-`.rs` source discovery).
    pub(crate) fn include_dispatch_names(&self) -> BTreeSet<String> {
        let mut names: BTreeSet<String> = ["include".to_owned()].into_iter().collect();
        loop {
            let mut changed = false;
            for (_, _, orig, alias) in &self.renames {
                if names.contains(orig) && names.insert(alias.clone()) {
                    changed = true;
                }
            }
            for m in &self.macros {
                if !names.contains(&m.name)
                    && m.callees.iter().any(|c| names.contains(c))
                    && names.insert(m.name.clone())
                {
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        names.remove("include");
        names
    }

    /// Check `needed_attrs` against the transitive repo-wide alias closure and
    /// `needed_macros` `(macro_name, caller_file)` against the transitive
    /// reachable macro call graph (including renamed macro imports and
    /// parent-to-child lexical inheritance).
    pub(crate) fn check(
        &self,
        needed_macros: &BTreeSet<(String, String)>,
        needed_attrs: &BTreeSet<String>,
    ) -> Option<String> {
        // 1. Transitive cross-file alias closure from test/cfg seed names.
        let mut tainted: BTreeSet<String> = [
            "test",
            "cfg",
            "cfg_attr",
            "include",
            "wasm_bindgen_test",
            "rstest",
            "test_case",
            "quickcheck",
            "proptest",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let mut derived_aliases = BTreeSet::new();
        loop {
            let mut changed = false;
            for (_, _, orig, alias) in &self.renames {
                if tainted.contains(orig) {
                    if derived_aliases.insert(alias.clone()) {
                        changed = true;
                    }
                    if tainted.insert(alias.clone()) {
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }

        for attr in needed_attrs {
            if derived_aliases.contains(attr) {
                return Some(format!(
                    "attribute `#[{attr}]` resolves to a cross-file test/cfg alias"
                ));
            }
        }

        // 2. Transitive test-generating macro propagation (including renamed
        //    macro imports like `use crate::make as build;` and parent-to-child
        //    lexical inheritance).
        if !needed_macros.is_empty() {
            let mut test_gen = vec![false; self.macros.len()];
            let mut test_names = BTreeSet::new();
            for (idx, m) in self.macros.iter().enumerate() {
                if macro_def_may_emit_test_attr(&m.tokens, &derived_aliases) {
                    test_gen[idx] = true;
                    test_names.insert(m.name.clone());
                }
            }
            // Propagate both call edges (`a!() => b!()`) AND rename edges
            // (`use crate::make as build;`).
            let mut renamed_test_macros = BTreeSet::new();
            loop {
                let mut changed = false;
                for (_, _, orig, alias) in &self.renames {
                    if test_names.contains(orig) {
                        if renamed_test_macros.insert(alias.clone()) {
                            changed = true;
                        }
                        if test_names.insert(alias.clone()) {
                            changed = true;
                        }
                    }
                }
                for (idx, m) in self.macros.iter().enumerate() {
                    if !test_gen[idx] && m.callees.iter().any(|c| test_names.contains(c)) {
                        test_gen[idx] = true;
                        test_names.insert(m.name.clone());
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }

            for (needed_name, caller_file) in needed_macros {
                if derived_aliases.contains(needed_name) {
                    return Some(format!(
                        "{caller_file}: macro `{needed_name}!` resolves to a cross-file test/cfg/include alias"
                    ));
                }
                if renamed_test_macros.contains(needed_name) {
                    return Some(format!(
                        "{caller_file}: renamed macro `{needed_name}!` resolves to a test-generating macro"
                    ));
                }
                for (idx, m) in self.macros.iter().enumerate() {
                    if !test_gen[idx] || m.name != *needed_name {
                        continue;
                    }
                    let reachable = m.exported
                        || self.has_macro_use
                        || self.has_unresolved_include
                        || self.imported_idents.contains(&m.name)
                        || self.is_ancestor_in_repo(&m.file, caller_file);
                    if reachable {
                        return Some(format!(
                            "{}: macro `{}!` can generate `#[test]` items",
                            m.file, m.name
                        ));
                    }
                }
            }
        }

        None
    }

    fn is_ancestor_in_repo(&self, parent_file: &str, child_file: &str) -> bool {
        if is_ancestor_module_file(parent_file, child_file) {
            return true;
        }
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(parent_file);
        visited.insert(parent_file);
        while let Some(cur) = queue.pop_front() {
            if let Some(children) = self.mod_children.get(cur) {
                for next in children {
                    if next == child_file {
                        return true;
                    }
                    if visited.insert(next.as_str()) {
                        queue.push_back(next.as_str());
                    }
                }
            }
        }
        false
    }
}

/// Return true if `parent_file` is a lexical Rust ancestor module of
/// `child_file` (so `macro_rules!` defined before `mod child;` in
/// `parent_file` is automatically inherited by `child_file` without
/// `#[macro_use]` or `#[macro_export]`).
fn is_ancestor_module_file(parent_file: &str, child_file: &str) -> bool {
    if parent_file == child_file {
        return false;
    }
    let (p_dir, p_name) = match parent_file.rsplit_once('/') {
        Some((d, n)) => (d, n),
        None => ("", parent_file),
    };
    let stem = p_name.strip_suffix(".rs").unwrap_or(p_name);
    let subtree_prefix = if matches!(stem, "lib" | "main" | "mod") {
        if p_dir.is_empty() {
            String::new()
        } else {
            format!("{p_dir}/")
        }
    } else if p_dir.is_empty() {
        format!("{stem}/")
    } else {
        format!("{p_dir}/{stem}/")
    };
    if subtree_prefix.is_empty() {
        true
    } else {
        child_file.starts_with(&subtree_prefix)
    }
}
