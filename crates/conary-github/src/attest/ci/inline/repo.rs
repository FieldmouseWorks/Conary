//! Cross-file repository index for inline Rust negative planning.
//!
//! Resolves:
//! - Transitive `use ... as ...` test/cfg attribute aliases across `.rs` files
//! - Transitive test-generating `macro_rules!` call graphs, renamed macro
//!   imports (`use crate::make as build;`), same-name re-export swaps
//!   (`pub use defs::a::make;` -> `pub use defs::b::make;`), complementary
//!   `#[cfg]` guard swaps, module re-export swaps, and parent-to-child lexical
//!   macro inheritance (`src/lib.rs` -> `src/child.rs`, `mod`/`#[path]`/`include!`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use proc_macro2::TokenStream;
use syn::UseTree;
use syn::visit::{self, Visit};

use super::super::tree::TreeIndex;
use super::attrs::{
    collect_macro_callees, enclosing_cfg_signature, has_macro_export_attr, has_macro_use_attr,
    macro_def_may_emit_test_attr, matches_alias, unraw,
};
use super::scan::{external_mod_candidate_paths, extract_include_paths};
use super::{extract_external_mods, split_leading_prefix};

pub(crate) type CfgSig = Vec<(String, String)>;
pub(crate) type DangerousBindingKey = (String, Vec<String>, CfgSig, String, String);
type ExtModBinding = (String, Vec<String>, CfgSig, String, String, Vec<String>);
type ModOrderEntry = (String, bool, CfgSig);

struct UseBinding {
    file: String,
    scope: Vec<String>,
    cfg_sig: CfgSig,
    full_src: String,
    orig: String,
    alias: String,
}

/// Repo-wide index of cross-file `use` bindings, `macro_rules!` definitions,
/// and explicit `mod` / `#[path = ...]` / `include!` edges collected from
/// source files in a revision.
#[derive(Default)]
pub(crate) struct RepoScan {
    renames: Vec<UseBinding>,
    direct_uses: Vec<UseBinding>,
    glob_uses: Vec<(String, Vec<String>, CfgSig, String)>,
    ext_mods: Vec<ExtModBinding>,
    mod_orders: BTreeMap<(String, Vec<String>), Vec<ModOrderEntry>>,
    macros: Vec<RepoMacroDef>,
    has_macro_use: bool,
    has_unresolved_include: bool,
    imported_idents: BTreeSet<String>,
    mod_children: BTreeMap<String, BTreeSet<String>>,
}

struct RepoMacroDef {
    file: String,
    scope: Vec<String>,
    cfg_sig: CfgSig,
    name: String,
    exported: bool,
    tokens: TokenStream,
    callees: BTreeSet<String>,
}

fn walk_use_tree(
    rel_path: &str,
    scope: &[String],
    cfg_sig: &CfgSig,
    prefix: &mut Vec<String>,
    tree: &UseTree,
    scan: &mut RepoScan,
) {
    match tree {
        UseTree::Path(p) => {
            prefix.push(unraw(&p.ident));
            walk_use_tree(rel_path, scope, cfg_sig, prefix, &p.tree, scan);
            prefix.pop();
        }
        UseTree::Group(g) => {
            for item in &g.items {
                walk_use_tree(rel_path, scope, cfg_sig, prefix, item, scan);
            }
        }
        UseTree::Rename(r) => {
            let orig = unraw(&r.ident);
            let alias = unraw(&r.rename);
            if alias != "_" {
                let mut full = prefix.clone();
                full.push(orig.clone());
                let resolved_orig = if orig == "self" {
                    prefix.last().cloned().unwrap_or(orig)
                } else {
                    orig
                };
                scan.renames.push(UseBinding {
                    file: rel_path.to_owned(),
                    scope: scope.to_vec(),
                    cfg_sig: cfg_sig.clone(),
                    full_src: full.join("::"),
                    orig: resolved_orig,
                    alias: alias.clone(),
                });
                scan.imported_idents.insert(alias);
            }
        }
        UseTree::Name(n) => {
            let name = unraw(&n.ident);
            if name != "_" {
                let mut full = prefix.clone();
                full.push(name.clone());
                let bound = if name == "self" {
                    prefix.last().cloned().unwrap_or(name)
                } else {
                    name
                };
                scan.direct_uses.push(UseBinding {
                    file: rel_path.to_owned(),
                    scope: scope.to_vec(),
                    cfg_sig: cfg_sig.clone(),
                    full_src: full.join("::"),
                    orig: bound.clone(),
                    alias: bound.clone(),
                });
                scan.imported_idents.insert(bound);
            }
        }
        UseTree::Glob(_) => {
            scan.glob_uses.push((
                rel_path.to_owned(),
                scope.to_vec(),
                cfg_sig.clone(),
                prefix.join("::"),
            ));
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
        let file_cfg = enclosing_cfg_signature(&file.attrs);
        struct Collector<'a> {
            rel_path: &'a str,
            scope: Vec<String>,
            cfg_sig: CfgSig,
            scan: &'a mut RepoScan,
        }
        impl<'ast> Visit<'ast> for Collector<'_> {
            fn visit_item_use(&mut self, u: &'ast syn::ItemUse) {
                let mut eff_cfg = self.cfg_sig.clone();
                eff_cfg.extend(enclosing_cfg_signature(&u.attrs));
                let mut prefix = Vec::new();
                walk_use_tree(
                    self.rel_path,
                    &self.scope,
                    &eff_cfg,
                    &mut prefix,
                    &u.tree,
                    self.scan,
                );
            }
            fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
                let has_mu = has_macro_use_attr(&m.attrs);
                if has_mu {
                    self.scan.has_macro_use = true;
                }
                let mut eff_cfg = self.cfg_sig.clone();
                eff_cfg.extend(enclosing_cfg_signature(&m.attrs));
                self.scan
                    .mod_orders
                    .entry((self.rel_path.to_owned(), self.scope.clone()))
                    .or_default()
                    .push((unraw(&m.ident), has_mu, eff_cfg));
                if m.content.is_some() {
                    let prev_cfg_len = self.cfg_sig.len();
                    self.cfg_sig.extend(enclosing_cfg_signature(&m.attrs));
                    self.scope.push(unraw(&m.ident));
                    visit::visit_item_mod(self, m);
                    self.scope.pop();
                    self.cfg_sig.truncate(prev_cfg_len);
                } else {
                    visit::visit_item_mod(self, m);
                }
            }
            fn visit_item_extern_crate(&mut self, ec: &'ast syn::ItemExternCrate) {
                let has_mu = has_macro_use_attr(&ec.attrs);
                if has_mu {
                    self.scan.has_macro_use = true;
                }
                let mut eff_cfg = self.cfg_sig.clone();
                eff_cfg.extend(enclosing_cfg_signature(&ec.attrs));
                self.scan
                    .mod_orders
                    .entry((self.rel_path.to_owned(), self.scope.clone()))
                    .or_default()
                    .push((format!("extern:{}", unraw(&ec.ident)), has_mu, eff_cfg));
                visit::visit_item_extern_crate(self, ec);
            }
            fn visit_item_macro(&mut self, m: &'ast syn::ItemMacro) {
                if m.mac.path.is_ident("macro_rules")
                    && let Some(id) = &m.ident
                {
                    let name = unraw(id);
                    let exported = has_macro_export_attr(&m.attrs);
                    let mut eff_cfg = self.cfg_sig.clone();
                    eff_cfg.extend(enclosing_cfg_signature(&m.attrs));
                    let mut callees = BTreeSet::new();
                    collect_macro_callees(&m.mac.tokens, &mut callees);
                    self.scan.macros.push(RepoMacroDef {
                        file: self.rel_path.to_owned(),
                        scope: self.scope.clone(),
                        cfg_sig: eff_cfg,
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
            cfg_sig: file_cfg,
            scan: self,
        };
        collector.visit_file(&file);

        let mut base_paths = vec![rel_path];
        base_paths.extend(logical_paths.iter().map(String::as_str));

        // Record explicit `mod` / `#[path = ...]` parent->child edges (through
        // tracked symlinks and logical alias paths) AND track effective
        // module-to-file bindings (including effective `#[cfg]`) so repathing
        // `#[path = "noop.rs"] mod defs;` -> `#[path = "gen.rs"] mod defs;` is
        // detected in dangerous bindings.
        if let Ok(exts) = extract_external_mods(src) {
            for ext in exts {
                let mut resolved_targets = Vec::new();
                for bp in &base_paths {
                    if let Ok(cands) = external_mod_candidate_paths(bp, &ext) {
                        for cand in cands {
                            if let Ok(Some(resolved)) = tree_idx.resolve(&cand) {
                                self.mod_children
                                    .entry(rel_path.to_owned())
                                    .or_default()
                                    .insert(resolved.clone());
                                if !resolved_targets.contains(&resolved) {
                                    resolved_targets.push(resolved);
                                }
                            }
                        }
                    }
                }
                if !resolved_targets.is_empty() {
                    self.ext_mods.push((
                        rel_path.to_owned(),
                        ext.scope.clone(),
                        ext.effective_cfg.clone(),
                        ext.name.clone(),
                        ext.path_attrs.join("|"),
                        resolved_targets,
                    ));
                }
            }
        }
        // Record bidirectional `include!("...")` lexical edges through symlinks.
        let (inc_paths, unresolved_inc, parse_ok) = extract_include_paths(src, extra_include_names);
        if unresolved_inc || !parse_ok {
            self.has_unresolved_include = true;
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

    /// Return scoped multiset counts of
    /// `(file_path, mod_scope, effective_cfg, full_source_path, binding_name)`
    /// for all derived test/cfg/include aliases, same-name re-exports, module
    /// re-exports of dangerous modules, glob re-exports, and test/include-generating
    /// macros. Tracking full source path AND effective `#[cfg]` ensures
    /// `pub use defs::a::make;` -> `pub use defs::b::make;`, explicit `as make`,
    /// and complementary `#[cfg]` guard swaps are all detected.
    pub(crate) fn dangerous_scoped_bindings(
        &self,
    ) -> (BTreeMap<DangerousBindingKey, usize>, BTreeSet<String>) {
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
            for (idx, b) in self.renames.iter().enumerate() {
                if matches_alias(&b.orig, &tainted) {
                    if !rename_tainted[idx] {
                        rename_tainted[idx] = true;
                        changed = true;
                    }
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
            for (idx, b) in self.renames.iter().enumerate() {
                if matches_alias(&b.orig, &test_names) {
                    if !rename_tainted[idx] {
                        rename_tainted[idx] = true;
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

        // Collect names of modules that host any test-generating macro or
        // tainted alias so swapping `pub use defs::a as m;` -> `pub use defs::b as m;`
        // or `pub use defs::b::*;` is also caught.
        let mut dangerous_modules = BTreeSet::new();
        let record_mod_names = |file: &str, scope: &[String], set: &mut BTreeSet<String>| {
            for seg in scope {
                set.insert(seg.clone());
            }
            let fname = file.rsplit('/').next().unwrap_or(file);
            let stem = fname.strip_suffix(".rs").unwrap_or(fname);
            if !matches!(stem, "lib" | "main" | "mod") {
                set.insert(stem.to_owned());
            } else if let Some((dir, _)) = file.rsplit_once('/')
                && let Some(parent) = dir.rsplit('/').next()
                && !parent.is_empty()
            {
                set.insert(parent.to_owned());
            }
        };
        let mut dangerous_files = BTreeSet::new();
        for (idx, m) in self.macros.iter().enumerate() {
            if test_gen[idx] {
                dangerous_files.insert(m.file.clone());
                record_mod_names(&m.file, &m.scope, &mut dangerous_modules);
            }
        }
        for (idx, b) in self.renames.iter().enumerate() {
            if rename_tainted[idx] {
                dangerous_files.insert(b.file.clone());
                record_mod_names(&b.file, &b.scope, &mut dangerous_modules);
            }
        }
        for b in &self.direct_uses {
            if matches_alias(&b.orig, &tainted) || matches_alias(&b.orig, &test_names) {
                dangerous_files.insert(b.file.clone());
                record_mod_names(&b.file, &b.scope, &mut dangerous_modules);
            }
        }
        loop {
            let mut changed = false;
            for (parent, children) in &self.mod_children {
                if !dangerous_files.contains(parent)
                    && children.iter().any(|c| dangerous_files.contains(c))
                    && dangerous_files.insert(parent.clone())
                {
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        loop {
            let mut changed = false;
            for b in self.renames.iter().chain(&self.direct_uses) {
                if matches_alias(&b.orig, &dangerous_modules)
                    && dangerous_modules.insert(b.alias.clone())
                {
                    changed = true;
                }
            }
            for (file, scope, _, full_src) in &self.glob_uses {
                if full_src
                    .split("::")
                    .any(|seg| matches_alias(seg, &dangerous_modules))
                {
                    if dangerous_files.insert(file.clone()) {
                        changed = true;
                    }
                    let prev_len = dangerous_modules.len();
                    record_mod_names(file, scope, &mut dangerous_modules);
                    if dangerous_modules.len() > prev_len {
                        changed = true;
                    }
                }
            }
            for (parent, children) in &self.mod_children {
                if !dangerous_files.contains(parent)
                    && children.iter().any(|c| dangerous_files.contains(c))
                    && dangerous_files.insert(parent.clone())
                {
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        let is_dangerous_ident = |ident: &str| {
            matches_alias(ident, &tainted)
                || matches_alias(ident, &test_names)
                || matches_alias(ident, &dangerous_modules)
        };

        let mut out: BTreeMap<DangerousBindingKey, usize> = BTreeMap::new();
        for (idx, b) in self.renames.iter().enumerate() {
            if rename_tainted[idx] || is_dangerous_ident(&b.orig) || is_dangerous_ident(&b.alias) {
                *out.entry((
                    b.file.clone(),
                    b.scope.clone(),
                    b.cfg_sig.clone(),
                    b.full_src.clone(),
                    b.alias.clone(),
                ))
                .or_insert(0) += 1;
            }
        }
        for b in &self.direct_uses {
            if is_dangerous_ident(&b.orig) || is_dangerous_ident(&b.alias) {
                *out.entry((
                    b.file.clone(),
                    b.scope.clone(),
                    b.cfg_sig.clone(),
                    b.full_src.clone(),
                    b.alias.clone(),
                ))
                .or_insert(0) += 1;
            }
        }
        for (file, scope, cfg_sig, full_src) in &self.glob_uses {
            if full_src
                .split("::")
                .any(|seg| matches_alias(seg, &dangerous_modules))
            {
                for name in test_names.iter().chain(&derived_aliases) {
                    *out.entry((
                        file.clone(),
                        scope.clone(),
                        cfg_sig.clone(),
                        format!("glob:{full_src}"),
                        name.clone(),
                    ))
                    .or_insert(0) += 1;
                }
            }
        }
        let dangerous_symbols: BTreeSet<String> =
            test_names.iter().chain(&derived_aliases).cloned().collect();
        for (file, scope, cfg_sig, mod_name, path_sig, targets) in &self.ext_mods {
            for target in targets {
                if dangerous_files.contains(target) {
                    *out.entry((
                        file.clone(),
                        scope.clone(),
                        cfg_sig.clone(),
                        format!("ext_mod:{mod_name}:{path_sig}->{target}"),
                        mod_name.clone(),
                    ))
                    .or_insert(0) += 1;
                }
            }
        }
        if !dangerous_symbols.is_empty() {
            for ((file, scope), entries) in &self.mod_orders {
                if entries.iter().any(|(_, has_mu, _)| *has_mu) {
                    let order_sig: String = entries
                        .iter()
                        .enumerate()
                        .map(|(idx, (name, has_mu, cfg))| format!("{idx}:{name}:{has_mu}:{cfg:?}"))
                        .collect::<Vec<_>>()
                        .join("|");
                    for sym in &dangerous_symbols {
                        *out.entry((
                            file.clone(),
                            scope.clone(),
                            Vec::new(),
                            format!("macro_use_order:{order_sig}"),
                            sym.clone(),
                        ))
                        .or_insert(0) += 1;
                    }
                }
            }
        }
        for (idx, m) in self.macros.iter().enumerate() {
            if test_gen[idx] {
                *out.entry((
                    m.file.clone(),
                    m.scope.clone(),
                    m.cfg_sig.clone(),
                    format!("macro:{}", m.name),
                    m.name.clone(),
                ))
                .or_insert(0) += 1;
            } else if is_dangerous_ident(&m.name) {
                // Record shadowing noop `macro_rules!` so deleting it to expose
                // a glob/exported test generator is detected as a binding diff.
                *out.entry((
                    m.file.clone(),
                    m.scope.clone(),
                    m.cfg_sig.clone(),
                    format!("shadow_macro:{}", m.name),
                    m.name.clone(),
                ))
                .or_insert(0) += 1;
            }
        }
        (out, dangerous_symbols)
    }

    /// Transitively propagate a set of newly dangerous binding names through
    /// unchanged downstream re-exports (matching ANY path segment, including
    /// module prefixes like `pub use crate::alias::chosen::make as build;`),
    /// downstream glob imports (`use crate::defs::*; make!();`), and wrapper
    /// macros (`macro_rules! wrap { () => { mid::make!(); }; }`).
    pub(crate) fn expand_newly_dangerous(
        &self,
        names: &mut BTreeSet<String>,
        dangerous_symbols: &BTreeSet<String>,
    ) {
        let record_mod = |file: &str, scope: &[String], set: &mut BTreeSet<String>| {
            for seg in scope {
                set.insert(seg.clone());
            }
            let fname = file.rsplit('/').next().unwrap_or(file);
            let stem = fname.strip_suffix(".rs").unwrap_or(fname);
            if !matches!(stem, "lib" | "main" | "mod") {
                set.insert(stem.to_owned());
            } else if let Some((dir, _)) = file.rsplit_once('/')
                && let Some(parent) = dir.rsplit('/').next()
                && !parent.is_empty()
            {
                set.insert(parent.to_owned());
            }
        };
        loop {
            let mut changed = false;
            for b in self.renames.iter().chain(&self.direct_uses) {
                if b.full_src.split("::").any(|seg| matches_alias(seg, names))
                    && names.insert(b.alias.clone())
                {
                    changed = true;
                }
            }
            for (file, scope, _, full_src) in &self.glob_uses {
                if full_src.split("::").any(|seg| matches_alias(seg, names)) {
                    let prev_len = names.len();
                    record_mod(file, scope, names);
                    for sym in dangerous_symbols {
                        names.insert(sym.clone());
                    }
                    if names.len() > prev_len {
                        changed = true;
                    }
                }
            }
            for m in &self.macros {
                if !names.contains(&m.name)
                    && m.callees.iter().any(|c| matches_alias(c, names))
                    && names.insert(m.name.clone())
                {
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// Collect all cross-file `include` alias names (`use std::include as load;`)
    /// and transitive `macro_rules!` wrapper names whose bodies invoke `include!`
    /// (for non-`.rs` source discovery).
    pub(crate) fn include_dispatch_names(&self) -> BTreeSet<String> {
        let mut names: BTreeSet<String> = ["include".to_owned()].into_iter().collect();
        loop {
            let mut changed = false;
            for b in &self.renames {
                if matches_alias(&b.orig, &names) && names.insert(b.alias.clone()) {
                    changed = true;
                }
            }
            for m in &self.macros {
                if !names.contains(&m.name)
                    && m.callees.iter().any(|c| matches_alias(c, &names))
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
