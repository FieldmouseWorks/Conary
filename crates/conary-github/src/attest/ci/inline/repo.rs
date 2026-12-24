//! Cross-file repository index for inline Rust negative planning.
//!
//! Resolves:
//! - Transitive `use ... as ...` test/cfg/include/data-include attribute and
//!   macro aliases across all discovered Rust source files
//! - Transitive test-generating `macro_rules!` call graphs and parent-to-child
//!   lexical macro inheritance (`mod`/`#[path]`/`include!` across symlinks)
//! - Complete structural binding signatures (`use`, `mod` headers/order/paths/
//!   `#[macro_use]`, `extern crate`, `macro_rules!` definitions/order, and
//!   `include!`) so ANY structural rebinding or lexical reordering in a
//!   repository containing test-generating macros or test/cfg/include aliases
//!   fails closed whenever any file invokes a dangerous symbol.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Range;

use proc_macro2::TokenStream;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, UseTree};

use super::super::tree::TreeIndex;
use super::attrs::{
    collect_macro_callees, enclosing_cfg_signature, has_macro_export_attr, has_macro_use_attr,
    macro_def_may_emit_test_attr, matches_alias, unraw,
};
use super::scan::{external_mod_candidate_paths, extract_include_paths};
use super::util::mod_header_sig;
use super::{extract_external_mods, split_leading_prefix};

struct UseRename {
    orig: String,
    alias: String,
}

/// Repo-wide index of cross-file `use` renames, `macro_rules!` definitions,
/// explicit `mod` / `#[path]` / `include!` edges, and per-file structural
/// binding signatures collected from source files in a revision.
#[derive(Default)]
pub(crate) struct RepoScan {
    renames: Vec<UseRename>,
    wildcard_aliases: BTreeSet<String>,
    has_dynamic_macro_alias: bool,
    macros: Vec<RepoMacroDef>,
    structural_items: BTreeMap<String, Vec<String>>,
    has_macro_use: bool,
    has_unresolved_include: bool,
    imported_idents: BTreeSet<String>,
    mod_children: BTreeMap<String, BTreeSet<String>>,
}

struct RepoMacroDef {
    file: String,
    name: String,
    exported: bool,
    tokens: TokenStream,
    callees: BTreeSet<String>,
}

fn span_with_attrs(span: proc_macro2::Span, attrs: &[Attribute]) -> Range<usize> {
    let mut range = span.byte_range();
    for attr in attrs {
        let ar = attr.span().byte_range();
        range.start = range.start.min(ar.start);
        range.end = range.end.max(ar.end);
    }
    range
}

fn walk_use_tree(prefix: &mut Vec<String>, tree: &UseTree, scan: &mut RepoScan) {
    match tree {
        UseTree::Path(p) => {
            prefix.push(unraw(&p.ident));
            walk_use_tree(prefix, &p.tree, scan);
            prefix.pop();
        }
        UseTree::Group(g) => {
            for item in &g.items {
                walk_use_tree(prefix, item, scan);
            }
        }
        UseTree::Rename(r) => {
            let orig = unraw(&r.ident);
            let alias = unraw(&r.rename);
            if alias != "_" {
                let resolved_orig = if orig == "self" {
                    prefix.last().cloned().unwrap_or(orig)
                } else {
                    orig
                };
                scan.renames.push(UseRename {
                    orig: resolved_orig,
                    alias: alias.clone(),
                });
                scan.imported_idents.insert(alias);
            }
        }
        UseTree::Name(n) => {
            let name = unraw(&n.ident);
            if name != "_" {
                let bound = if name == "self" {
                    prefix.last().cloned().unwrap_or(name)
                } else {
                    name
                };
                scan.imported_idents.insert(bound);
            }
        }
        UseTree::Glob(_) => {}
    }
}

fn tokens_contain_pound(tokens: &TokenStream) -> bool {
    use proc_macro2::TokenTree;
    for tt in tokens.clone() {
        match tt {
            TokenTree::Punct(p) if p.as_char() == '#' => return true,
            TokenTree::Group(g) if tokens_contain_pound(&g.stream()) => return true,
            _ => {}
        }
    }
    false
}

fn scan_macro_def_reexports(
    tokens: &TokenStream,
    renames: &mut Vec<UseRename>,
    wildcard_aliases: &mut BTreeSet<String>,
    has_dynamic_alias: &mut bool,
    mentions_binding_kw: &mut bool,
) {
    use proc_macro2::TokenTree;
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if let TokenTree::Ident(id) = &tts[i] {
            let s = unraw(id);
            if matches!(s.as_str(), "use" | "mod" | "extern") {
                *mentions_binding_kw = true;
            }
            if s == "as" {
                // `orig as alias`, `$m as alias`, or `... as $alias`.
                match tts.get(i + 1) {
                    Some(TokenTree::Ident(alias)) => {
                        let a = unraw(alias);
                        if a != "_" {
                            if i >= 2
                                && matches!(tts.get(i - 2), Some(TokenTree::Punct(p)) if p.as_char() == '$')
                            {
                                wildcard_aliases.insert(a);
                            } else if i >= 1
                                && let Some(TokenTree::Ident(orig)) = tts.get(i - 1)
                            {
                                renames.push(UseRename {
                                    orig: unraw(orig),
                                    alias: a,
                                });
                            } else {
                                wildcard_aliases.insert(a);
                            }
                        }
                    }
                    Some(TokenTree::Punct(p)) if p.as_char() == '$' => {
                        *has_dynamic_alias = true;
                    }
                    _ => {}
                }
            }
        }
        if let TokenTree::Group(g) = &tts[i] {
            scan_macro_def_reexports(
                &g.stream(),
                renames,
                wildcard_aliases,
                has_dynamic_alias,
                mentions_binding_kw,
            );
        }
    }
}

impl RepoScan {
    pub(crate) fn ingest_file(
        &mut self,
        rel_path: &str,
        logical_paths: &[String],
        src: &str,
        extra_include_names: &BTreeSet<String>,
        tree_idx: &TreeIndex,
    ) {
        let (_, _, clean) = split_leading_prefix(src);
        let Ok(file) = syn::parse_file(clean) else {
            return;
        };
        let mut sig = Vec::new();
        for attr in &file.attrs {
            sig.push(format!(
                "file_attr:{}",
                clean[attr.span().byte_range()].trim()
            ));
        }

        struct Collector<'a> {
            rel_path: &'a str,
            clean: &'a str,
            scope: Vec<String>,
            sig: Vec<String>,
            scan: &'a mut RepoScan,
        }
        impl<'ast> Visit<'ast> for Collector<'_> {
            fn visit_item_use(&mut self, u: &'ast syn::ItemUse) {
                let text = self.clean[span_with_attrs(u.span(), &u.attrs)].trim();
                self.sig
                    .push(format!("use:{}:{text}", self.scope.join("::")));
                let mut prefix = Vec::new();
                walk_use_tree(&mut prefix, &u.tree, self.scan);
            }
            fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
                if has_macro_use_attr(&m.attrs) {
                    self.scan.has_macro_use = true;
                }
                self.sig.push(format!(
                    "mod:{}:{}:{}",
                    self.scope.join("::"),
                    m.content.is_some(),
                    mod_header_sig(self.clean, m)
                ));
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
                let text = self.clean[span_with_attrs(ec.span(), &ec.attrs)].trim();
                self.sig
                    .push(format!("extern_crate:{}:{text}", self.scope.join("::")));
                visit::visit_item_extern_crate(self, ec);
            }
            fn visit_item_macro(&mut self, m: &'ast syn::ItemMacro) {
                if m.mac.path.is_ident("macro_rules")
                    && let Some(id) = &m.ident
                {
                    let name = unraw(id);
                    let exported = has_macro_export_attr(&m.attrs);
                    let eff_cfg = enclosing_cfg_signature(&m.attrs);
                    let mut callees = BTreeSet::new();
                    collect_macro_callees(&m.mac.tokens, &mut callees);
                    let direct_test = macro_def_may_emit_test_attr(&m.mac.tokens, &BTreeSet::new());
                    let mut mentions_binding_kw = false;
                    scan_macro_def_reexports(
                        &m.mac.tokens,
                        &mut self.scan.renames,
                        &mut self.scan.wildcard_aliases,
                        &mut self.scan.has_dynamic_macro_alias,
                        &mut mentions_binding_kw,
                    );
                    if !callees.is_empty()
                        || direct_test
                        || mentions_binding_kw
                        || tokens_contain_pound(&m.mac.tokens)
                    {
                        let body = m.mac.tokens.to_string();
                        self.sig.push(format!(
                            "macro_rules:{}:{name}:{exported}:{eff_cfg:?}:{body}",
                            self.scope.join("::")
                        ));
                    } else {
                        self.sig.push(format!(
                            "macro_rules:{}:{name}:{exported}:{eff_cfg:?}",
                            self.scope.join("::")
                        ));
                    }
                    self.scan.macros.push(RepoMacroDef {
                        file: self.rel_path.to_owned(),
                        name,
                        exported,
                        tokens: m.mac.tokens.clone(),
                        callees,
                    });
                } else {
                    // Record every item-level macro invocation (such as
                    // `include!(...)` or `bind!(gen_m);`) so changing its
                    // arguments or path invalidates the structural signature.
                    let text = self.clean[span_with_attrs(m.span(), &m.attrs)].trim();
                    self.sig
                        .push(format!("item_macro:{}:{text}", self.scope.join("::")));
                }
                visit::visit_item_macro(self, m);
            }
        }
        let mut collector = Collector {
            rel_path,
            clean,
            scope: Vec::new(),
            sig,
            scan: self,
        };
        collector.visit_file(&file);
        let collected_sig = collector.sig;
        if !collected_sig.is_empty() {
            self.structural_items
                .insert(rel_path.to_owned(), collected_sig);
        }

        let mut base_paths = vec![rel_path];
        base_paths.extend(logical_paths.iter().map(String::as_str));

        if let Ok(exts) = extract_external_mods(src) {
            for ext in exts {
                for bp in &base_paths {
                    if let Ok(cands) = external_mod_candidate_paths(bp, &ext) {
                        for cand in cands {
                            if let Ok(Some(resolved)) = tree_idx.resolve(&cand) {
                                self.mod_children
                                    .entry(rel_path.to_owned())
                                    .or_default()
                                    .insert(resolved);
                            }
                        }
                    }
                }
            }
        }
        let (inc_paths, unresolved_inc, parse_ok) = extract_include_paths(src, extra_include_names);
        if unresolved_inc || !parse_ok {
            self.has_unresolved_include = true;
        }
        for bp in &base_paths {
            let base_dir = bp.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            for inc in &inc_paths {
                let raw = if base_dir.is_empty() {
                    inc.clone()
                } else {
                    format!("{base_dir}/{inc}")
                };
                if let Ok(Some(resolved)) = tree_idx.resolve(&raw) {
                    self.mod_children
                        .entry(resolved.clone())
                        .or_default()
                        .insert(rel_path.to_owned());
                    self.mod_children
                        .entry(rel_path.to_owned())
                        .or_default()
                        .insert(resolved);
                }
            }
        }
    }

    /// Complete per-file structural signature of all items that affect Rust
    /// macro/attribute name resolution (`file_attr`, `use`, `mod` headers/order/
    /// `#[path]`/`#[cfg]`/`#[macro_use]`, `extern crate`, `macro_rules!` defs/
    /// order, and `include!`), ignoring pure function-body/struct edits.
    pub(crate) fn structural_sig(&self) -> &BTreeMap<String, Vec<String>> {
        &self.structural_items
    }

    pub(crate) fn has_dynamic_macro_alias(&self) -> bool {
        self.has_dynamic_macro_alias
    }

    /// Return the transitive closure of all dangerous symbol names in this
    /// revision: derived aliases of `test`/`cfg`/`cfg_attr`/`include` plus all
    /// test/include/external-mod-generating `macro_rules!`, their renamed
    /// aliases (including macro-synthesized `pub use crate::$m as alias;`), and
    /// transitive wrapper macros. Empty for normal Rust repos.
    pub(crate) fn dangerous_symbols(&self) -> BTreeSet<String> {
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
        let mut derived_aliases: BTreeSet<String> = self.wildcard_aliases.clone();
        tainted.extend(self.wildcard_aliases.iter().cloned());
        loop {
            let mut changed = false;
            for b in &self.renames {
                if matches_alias(&b.orig, &tainted) {
                    if derived_aliases.insert(b.alias.clone()) {
                        changed = true;
                    }
                    if tainted.insert(b.alias.clone()) {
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
            for b in &self.renames {
                if matches_alias(&b.orig, &test_names) && test_names.insert(b.alias.clone()) {
                    changed = true;
                }
            }
            for (idx, m) in self.macros.iter().enumerate() {
                if !test_gen[idx] && m.callees.iter().any(|c| matches_alias(c, &test_names)) {
                    test_gen[idx] = true;
                    test_names.insert(m.name.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        test_names.union(&derived_aliases).cloned().collect()
    }

    /// Collect all cross-file `include` alias names (`use std::include as load;`)
    /// and transitive `macro_rules!` wrapper names whose bodies invoke `include!`.
    pub(crate) fn include_dispatch_names(&self) -> BTreeSet<String> {
        let (aliases, wrappers) = self.dispatch_names_from(&["include"]);
        aliases.union(&wrappers).cloned().collect()
    }

    /// Collect `(direct_aliases, wrapper_macros)` for `include_str!` /
    /// `include_bytes!`. Direct aliases (`pub use std::include_str as fixture;`)
    /// preserve their literal path argument; wrapper macros (`macro_rules!
    /// fixture { ($f:expr) => { include_str!(concat!("data/", $f)) }; }`) can
    /// transform path arguments and must fail closed when invoked.
    pub(crate) fn data_include_dispatch_names(&self) -> (BTreeSet<String>, BTreeSet<String>) {
        self.dispatch_names_from(&["include_str", "include_bytes"])
    }

    fn dispatch_names_from(&self, seeds: &[&str]) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut direct: BTreeSet<String> = seeds
            .iter()
            .map(|s| (*s).to_owned())
            .chain(self.wildcard_aliases.iter().cloned())
            .collect();
        let mut wrappers: BTreeSet<String> = BTreeSet::new();
        loop {
            let mut changed = false;
            for b in &self.renames {
                if matches_alias(&b.orig, &direct) && direct.insert(b.alias.clone()) {
                    changed = true;
                }
                if matches_alias(&b.orig, &wrappers) && wrappers.insert(b.alias.clone()) {
                    changed = true;
                }
            }
            for m in &self.macros {
                if !wrappers.contains(&m.name)
                    && m.callees
                        .iter()
                        .any(|c| matches_alias(c, &direct) || matches_alias(c, &wrappers))
                    && wrappers.insert(m.name.clone())
                {
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for seed in seeds {
            direct.remove(*seed);
        }
        (direct, wrappers)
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
        let mut derived_aliases: BTreeSet<String> = self.wildcard_aliases.clone();
        tainted.extend(self.wildcard_aliases.iter().cloned());
        loop {
            let mut changed = false;
            for b in &self.renames {
                if matches_alias(&b.orig, &tainted) {
                    if derived_aliases.insert(b.alias.clone()) {
                        changed = true;
                    }
                    if tainted.insert(b.alias.clone()) {
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }

        if self.has_dynamic_macro_alias && (!needed_attrs.is_empty() || !needed_macros.is_empty()) {
            return Some(
                "repository defines a macro synthesizing dynamic `use ... as $alias` re-exports that cannot be resolved statically".into(),
            );
        }

        for attr in needed_attrs {
            if matches_alias(attr, &derived_aliases) {
                return Some(format!(
                    "attribute `#[{attr}]` resolves to a cross-file test/cfg alias"
                ));
            }
        }

        if !needed_macros.is_empty() {
            let mut test_gen = vec![false; self.macros.len()];
            let mut test_names = BTreeSet::new();
            for (idx, m) in self.macros.iter().enumerate() {
                if macro_def_may_emit_test_attr(&m.tokens, &derived_aliases) {
                    test_gen[idx] = true;
                    test_names.insert(m.name.clone());
                }
            }
            let mut renamed_test_macros = BTreeSet::new();
            loop {
                let mut changed = false;
                for b in &self.renames {
                    if matches_alias(&b.orig, &test_names) {
                        if renamed_test_macros.insert(b.alias.clone()) {
                            changed = true;
                        }
                        if test_names.insert(b.alias.clone()) {
                            changed = true;
                        }
                    }
                }
                for (idx, m) in self.macros.iter().enumerate() {
                    if !test_gen[idx] && m.callees.iter().any(|c| matches_alias(c, &test_names)) {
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
                if matches_alias(needed_name, &derived_aliases) {
                    return Some(format!(
                        "{caller_file}: macro `{needed_name}!` resolves to a cross-file test/cfg/include alias"
                    ));
                }
                if matches_alias(needed_name, &renamed_test_macros) {
                    return Some(format!(
                        "{caller_file}: renamed macro `{needed_name}!` resolves to a test-generating macro"
                    ));
                }
                for (idx, m) in self.macros.iter().enumerate() {
                    if !test_gen[idx] {
                        continue;
                    }
                    let name_matches =
                        m.name == *needed_name || (!m.name.is_ascii() && !needed_name.is_ascii());
                    if !name_matches {
                        continue;
                    }
                    let reachable = m.exported
                        || self.has_macro_use
                        || self.has_unresolved_include
                        || matches_alias(&m.name, &self.imported_idents)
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
