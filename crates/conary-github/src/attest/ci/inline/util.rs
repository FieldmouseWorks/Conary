//! Lexical prefix stripping, AST key/namespace helpers, and nested test-item
//! inspection for inline Rust negative planning.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, Item, UseTree};

use super::attrs::{
    ItemClass, classify_attrs, collect_unknown_meta_names, enclosing_cfg_signature,
    macro_def_may_emit_test_attr, macro_invocation_mentions_test, mod_path_attrs, unraw,
};
use super::{ExternalModDecl, InnerTestItem, Namespace};

/// Single-segment rustc built-in attributes that are inert when unshadowed
/// (excluding `derive`, which is only built-in as a `#[derive(...)]` list).
pub(super) const BUILTIN_SINGLE_ATTRS: &[&str] = &[
    "allow",
    "warn",
    "deny",
    "forbid",
    "expect",
    "cfg",
    "cfg_attr",
    "doc",
    "inline",
    "must_use",
    "cold",
    "deprecated",
    "repr",
    "no_mangle",
    "export_name",
    "link_section",
    "track_caller",
    "automatically_derived",
    "non_exhaustive",
    "macro_export",
    "macro_use",
    "path",
];

/// Built-in `core`/`std` derive traits that cannot generate `#[test]` items
/// when unshadowed.
pub(super) const BUILTIN_DERIVES: &[&str] = &[
    "Clone",
    "Copy",
    "Debug",
    "Default",
    "PartialEq",
    "Eq",
    "PartialOrd",
    "Ord",
    "Hash",
];

/// Crate/attribute roots whose shadowing invalidates rustc's built-in `#[test]`
/// or `#[core|std::prelude::*::test]` classification.
pub(super) const BUILTIN_TEST_ROOTS: &[&str] = &["test", "core", "std", "ignore", "should_panic"];

pub(super) fn is_exemptible_shadow_name(name: &str) -> bool {
    super::tokens::TOOL_NAMESPACES.contains(&name)
        || BUILTIN_SINGLE_ATTRS.contains(&name)
        || name == "derive"
        || BUILTIN_DERIVES.contains(&name)
        || BUILTIN_TEST_ROOTS.contains(&name)
}

/// Insert every built-in tool, attribute, derive, and test-root name into `out`
/// when a repository has unresolved includes, dynamic macro aliases, or a glob
/// import beside `include!`.
pub(in crate::attest::ci) fn insert_all_exemptible_names(out: &mut BTreeSet<String>) {
    for &n in super::tokens::TOOL_NAMESPACES
        .iter()
        .chain(BUILTIN_SINGLE_ATTRS)
        .chain(BUILTIN_DERIVES)
        .chain(BUILTIN_TEST_ROOTS)
        .chain(&["derive"])
    {
        out.insert(n.to_owned());
    }
}

/// Extract non-builtin attribute and `#[derive(...)]` trait names from attribute
/// brackets inside a local `macro_rules!` definition's token stream (including
/// brackets split across repetition groups such as
/// `# $([derive(markers::Debug)] ...)*`) so invoking the local macro propagates
/// proc-macro derives/attributes into `unknown_attrs`.
pub(super) fn collect_macro_body_attr_names(
    tokens: &proc_macro2::TokenStream,
    local_namespaces: &BTreeSet<String>,
    has_glob_use: bool,
    out: &mut BTreeSet<String>,
) {
    use proc_macro2::{Delimiter, TokenTree};
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if let TokenTree::Group(g) = &tts[i] {
            if g.delimiter() == Delimiter::Bracket {
                let inner = g.stream();
                if let Ok(meta) = syn::parse2::<syn::Meta>(inner.clone()) {
                    collect_unknown_meta_names(&meta, local_namespaces, has_glob_use, out);
                } else {
                    let inner_tts: Vec<TokenTree> = inner.clone().into_iter().collect();
                    let preceded_by_hash_or_metavar = (i >= 1
                        && matches!(&tts[i - 1], TokenTree::Punct(p) if p.as_char() == '#'))
                        || (i >= 2
                            && matches!(&tts[i - 2], TokenTree::Punct(p) if p.as_char() == '#')
                            && matches!(&tts[i - 1], TokenTree::Punct(p) if p.as_char() == '!'))
                        || (i >= 2
                            && matches!(&tts[i - 2], TokenTree::Punct(p) if p.as_char() == '$')
                            && matches!(&tts[i - 1], TokenTree::Ident(_)));
                    let looks_like_attr_or_derive = matches!(
                        inner_tts.first(),
                        Some(TokenTree::Ident(id))
                            if matches!(unraw(id).as_str(), "derive" | "cfg_attr")
                    ) || matches!(
                        inner_tts.first(),
                        Some(TokenTree::Punct(p)) if p.as_char() == '$'
                    ) || matches!(
                        (inner_tts.first(), inner_tts.get(1)),
                        (Some(TokenTree::Ident(_)), Some(TokenTree::Punct(p)))
                            if p.as_char() == ':'
                    );
                    if preceded_by_hash_or_metavar || looks_like_attr_or_derive {
                        super::attrs::collect_token_attr_names(&inner, out);
                    }
                }
            }
            collect_macro_body_attr_names(&g.stream(), local_namespaces, has_glob_use, out);
        }
    }
}

/// Collect canonical signatures of all Rust doc-comment blocks (`///`, `//!`,
/// `/** */`, `#[doc = "..."]`, `#[doc = include_str!(...)]`, and `cfg_attr`
/// docs) in `file` that contain Markdown code fences (`` ``` `` or `~~~`),
/// 4-space/tab indented code lines, or non-literal doc expressions — i.e.,
/// blocks that `rustdoc --test` may execute as doctests.
pub(super) fn collect_doctest_blocks(clean: &str, file: &syn::File) -> Vec<String> {
    struct DocCollector<'a> {
        clean: &'a str,
        cfg_stack: Vec<(String, String)>,
        blocks: Vec<String>,
    }
    impl DocCollector<'_> {
        fn inspect_attrs(&mut self, attrs: &[Attribute]) {
            let mut doc_lines: Vec<String> = Vec::new();
            let mut has_dynamic_doc = false;
            for attr in attrs {
                collect_doc_attr_values(
                    self.clean,
                    &attr.meta,
                    &mut doc_lines,
                    &mut has_dynamic_doc,
                );
            }
            let mut eff_cfg = self.cfg_stack.clone();
            eff_cfg.extend(enclosing_cfg_signature(attrs));
            if has_dynamic_doc {
                self.blocks
                    .push(format!("dynamic:{eff_cfg:?}:{}", doc_lines.join("\n")));
                return;
            }
            if doc_lines.is_empty() {
                return;
            }
            let combined = doc_lines.join("\n");
            let may_have_doctest = combined.lines().any(line_may_start_doctest);
            if may_have_doctest {
                self.blocks.push(format!("{eff_cfg:?}:{combined}"));
            }
        }
    }
    impl<'ast> Visit<'ast> for DocCollector<'_> {
        fn visit_file(&mut self, f: &'ast syn::File) {
            self.inspect_attrs(&f.attrs);
            let prev = self.cfg_stack.len();
            self.cfg_stack.extend(enclosing_cfg_signature(&f.attrs));
            visit::visit_file(self, f);
            self.cfg_stack.truncate(prev);
        }
        fn visit_item(&mut self, i: &'ast Item) {
            let attrs = outer_attrs(i);
            self.inspect_attrs(attrs);
            let prev = self.cfg_stack.len();
            self.cfg_stack.extend(enclosing_cfg_signature(attrs));
            if let Item::Mod(m) = i {
                self.inspect_attrs(&m.attrs);
                self.cfg_stack.extend(enclosing_cfg_signature(&m.attrs));
            }
            visit::visit_item(self, i);
            self.cfg_stack.truncate(prev);
        }
        fn visit_impl_item(&mut self, i: &'ast syn::ImplItem) {
            let attrs = match i {
                syn::ImplItem::Const(x) => &x.attrs[..],
                syn::ImplItem::Fn(x) => &x.attrs[..],
                syn::ImplItem::Type(x) => &x.attrs[..],
                syn::ImplItem::Macro(x) => &x.attrs[..],
                _ => &[],
            };
            self.inspect_attrs(attrs);
            let prev = self.cfg_stack.len();
            self.cfg_stack.extend(enclosing_cfg_signature(attrs));
            visit::visit_impl_item(self, i);
            self.cfg_stack.truncate(prev);
        }
        fn visit_trait_item(&mut self, i: &'ast syn::TraitItem) {
            let attrs = match i {
                syn::TraitItem::Const(x) => &x.attrs[..],
                syn::TraitItem::Fn(x) => &x.attrs[..],
                syn::TraitItem::Type(x) => &x.attrs[..],
                syn::TraitItem::Macro(x) => &x.attrs[..],
                _ => &[],
            };
            self.inspect_attrs(attrs);
            let prev = self.cfg_stack.len();
            self.cfg_stack.extend(enclosing_cfg_signature(attrs));
            visit::visit_trait_item(self, i);
            self.cfg_stack.truncate(prev);
        }
        fn visit_variant(&mut self, v: &'ast syn::Variant) {
            self.inspect_attrs(&v.attrs);
            visit::visit_variant(self, v);
        }
        fn visit_field(&mut self, f: &'ast syn::Field) {
            self.inspect_attrs(&f.attrs);
            visit::visit_field(self, f);
        }
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            let s = mac.tokens.to_string();
            if s.contains("```") || s.contains("~~~") {
                self.blocks
                    .push(format!("macro_doc:{:?}:{s}", self.cfg_stack));
            }
            visit::visit_macro(self, mac);
        }
    }
    let mut c = DocCollector {
        clean,
        cfg_stack: Vec::new(),
        blocks: Vec::new(),
    };
    c.visit_file(file);
    c.blocks
}

fn line_may_start_doctest(line: &str) -> bool {
    // Check both raw line (for `///    code` with no separating space) and
    // line after stripping Markdown blockquote markers (`> `).
    if line.starts_with("    ") || line.starts_with('\t') {
        return true;
    }
    let mut cur = line.trim_start();
    if cur.starts_with("```") || cur.starts_with("~~~") {
        return true;
    }
    while let Some(after_gt) = cur.strip_prefix('>') {
        let after_one_space = after_gt.strip_prefix(' ').unwrap_or(after_gt);
        if after_gt.starts_with("    ")
            || after_gt.starts_with('\t')
            || after_one_space.starts_with("    ")
            || after_one_space.starts_with('\t')
        {
            return true;
        }
        cur = after_one_space.trim_start();
        if cur.starts_with("```") || cur.starts_with("~~~") {
            return true;
        }
    }
    false
}

/// Extract literal file paths referenced via `#[doc = include_str!("...")]`
/// (including cross-file `include_str` aliases) across a Rust source file.
/// Returns `(paths, has_unresolved_doc_include)`.
pub(in crate::attest::ci) fn extract_doc_include_paths(
    src: &str,
    extra_data_include_names: &BTreeSet<String>,
    extra_data_wrapper_names: &BTreeSet<String>,
) -> (Vec<String>, bool) {
    let (_, _, clean) = split_leading_prefix(src);
    let Ok(file) = syn::parse_file(clean) else {
        return (Vec::new(), false);
    };
    struct DocIncFinder<'a> {
        names: &'a BTreeSet<String>,
        wrappers: &'a BTreeSet<String>,
        paths: Vec<String>,
        unresolved: bool,
    }
    impl DocIncFinder<'_> {
        fn inspect_meta(&mut self, meta: &syn::Meta) {
            let path = meta.path();
            if path.leading_colon.is_none()
                && path.segments.len() == 1
                && unraw(&path.segments[0].ident) == "doc"
            {
                if let syn::Meta::NameValue(nv) = meta
                    && !matches!(
                        &nv.value,
                        syn::Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Str(_),
                            ..
                        })
                    )
                {
                    if let syn::Expr::Macro(m) = &nv.value {
                        let mname = super::attrs::path_last_segment(&m.mac.path);
                        if super::attrs::matches_alias(&mname, self.wrappers) {
                            self.unresolved = true;
                        } else if mname == "include_str"
                            || super::attrs::matches_alias(&mname, self.names)
                        {
                            if let Ok(lit) = syn::parse2::<syn::LitStr>(m.mac.tokens.clone()) {
                                self.paths.push(lit.value());
                            } else {
                                self.unresolved = true;
                            }
                        } else {
                            self.unresolved = true;
                        }
                    } else {
                        self.unresolved = true;
                    }
                }
                return;
            }
            if path.leading_colon.is_none()
                && path.segments.len() == 1
                && unraw(&path.segments[0].ident) == "cfg_attr"
                && let syn::Meta::List(list) = meta
                && list.tokens.to_string().contains("doc")
            {
                self.unresolved = true;
            }
        }
    }
    impl<'ast> Visit<'ast> for DocIncFinder<'_> {
        fn visit_attribute(&mut self, attr: &'ast Attribute) {
            self.inspect_meta(&attr.meta);
            visit::visit_attribute(self, attr);
        }
    }
    let mut finder = DocIncFinder {
        names: extra_data_include_names,
        wrappers: extra_data_wrapper_names,
        paths: Vec::new(),
        unresolved: false,
    };
    finder.visit_file(&file);
    (finder.paths, finder.unresolved)
}

fn collect_doc_attr_values(
    clean: &str,
    meta: &syn::Meta,
    out: &mut Vec<String>,
    has_dynamic: &mut bool,
) {
    let path = meta.path();
    let is_doc = path.leading_colon.is_none()
        && path.segments.len() == 1
        && unraw(&path.segments[0].ident) == "doc";
    if is_doc {
        if let syn::Meta::NameValue(nv) = meta {
            if let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(s),
                ..
            }) = &nv.value
            {
                out.push(s.value());
            } else {
                // e.g. `#[doc = include_str!("README.md")]`
                *has_dynamic = true;
                out.push(clean[nv.value.span().byte_range()].trim().to_owned());
            }
        }
        return;
    }
    if path.leading_colon.is_none()
        && path.segments.len() == 1
        && unraw(&path.segments[0].ident) == "cfg_attr"
        && let syn::Meta::List(list) = meta
    {
        let s = list.tokens.to_string();
        if s.contains("doc") {
            *has_dynamic = true;
            out.push(s);
        }
    }
}

/// Return true if `head_blocks` adds or modifies any potential doctest block
/// compared to `base_blocks` (multiset containment).
pub(super) fn has_added_or_changed_doctest(base_blocks: &[String], head_blocks: &[String]) -> bool {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for b in base_blocks {
        *counts.entry(b.as_str()).or_default() += 1;
    }
    for h in head_blocks {
        match counts.get_mut(h.as_str()) {
            Some(c) if *c > 0 => *c -= 1,
            _ => return true,
        }
    }
    false
}

/// Split any leading UTF-8 BOM and valid Rust shebang (`#!` NOT followed by
/// `[` after skipping Rust `Pattern_White_Space` and comments, matching
/// `rustc_lexer`) before passing source text to `syn::parse_file`.
pub(in crate::attest::ci) fn split_leading_prefix(src: &str) -> (&str, Option<&str>, &str) {
    let without_bom = src.strip_prefix('\u{feff}').unwrap_or(src);
    let bom_len = src.len() - without_bom.len();
    if let Some(after_bang) = without_bom.strip_prefix("#!")
        && !skip_ws_and_comments(after_bang).starts_with('[')
    {
        let shebang_end = without_bom
            .find('\n')
            .map(|idx| idx + 1)
            .unwrap_or(without_bom.len());
        let prefix = &src[..bom_len + shebang_end];
        let shebang = &without_bom[..shebang_end];
        let clean = &without_bom[shebang_end..];
        return (prefix, Some(shebang), clean);
    }
    (&src[..bom_len], None, without_bom)
}

/// Exact Rust `Pattern_White_Space` set (`rustc_lexer::is_whitespace`),
/// including bidi marks `U+200E` / `U+200F` that `str::trim_start` misses.
fn is_rust_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{0085}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

fn skip_ws_and_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start_matches(is_rust_whitespace);
        if let Some(rest) = s.strip_prefix("//") {
            match rest.find('\n') {
                Some(nl) => s = &rest[nl + 1..],
                None => return "",
            }
            continue;
        }
        if let Some(mut rest) = s.strip_prefix("/*") {
            let mut depth = 1usize;
            while depth > 0 && !rest.is_empty() {
                if let Some(r) = rest.strip_prefix("/*") {
                    depth += 1;
                    rest = r;
                } else if let Some(r) = rest.strip_prefix("*/") {
                    depth -= 1;
                    rest = r;
                } else {
                    let ch = rest.chars().next().unwrap();
                    rest = &rest[ch.len_utf8()..];
                }
            }
            s = rest;
            continue;
        }
        return s;
    }
}

pub(super) fn outer_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

pub(super) fn item_byte_range(item: &Item, attrs: &[Attribute]) -> Range<usize> {
    let mut range = item.span().byte_range();
    for attr in attrs {
        let ar = attr.span().byte_range();
        range.start = range.start.min(ar.start);
        range.end = range.end.max(ar.end);
    }
    range
}

pub(super) fn item_key(item: &Item) -> Option<(String, String)> {
    match item {
        Item::Fn(i) => Some(("fn".into(), unraw(&i.sig.ident))),
        Item::Mod(i) => Some(("mod".into(), unraw(&i.ident))),
        Item::Struct(i) => Some(("struct".into(), unraw(&i.ident))),
        Item::Enum(i) => Some(("enum".into(), unraw(&i.ident))),
        Item::Union(i) => Some(("union".into(), unraw(&i.ident))),
        Item::Trait(i) => Some(("trait".into(), unraw(&i.ident))),
        Item::TraitAlias(i) => Some(("trait".into(), unraw(&i.ident))),
        Item::Type(i) => Some(("type".into(), unraw(&i.ident))),
        Item::Const(i) => {
            let name = unraw(&i.ident);
            (name != "_").then(|| ("const".into(), name))
        }
        Item::Static(i) => Some(("static".into(), unraw(&i.ident))),
        Item::ExternCrate(i) => {
            let name = i
                .rename
                .as_ref()
                .map(|(_, id)| unraw(id))
                .unwrap_or_else(|| unraw(&i.ident));
            (name != "_").then(|| ("extern_crate".into(), name))
        }
        Item::Macro(i) => {
            if is_macro_rules_item(item) {
                i.ident
                    .as_ref()
                    .map(|id| ("macro_rules!".into(), unraw(id)))
            } else {
                None
            }
        }
        Item::Use(_) | Item::Impl(_) | Item::ForeignMod(_) | _ => None,
    }
}

/// Map a Rust item to its `(Namespace, name)` binding(s). Anonymous constants
/// (`const _: () = ();`) introduce no named binding and return empty.
pub(super) fn item_namespaces(item: &Item) -> Vec<(Namespace, String)> {
    match item {
        Item::Fn(i) => vec![(Namespace::Value, unraw(&i.sig.ident))],
        Item::Const(i) => {
            let name = unraw(&i.ident);
            if name == "_" {
                Vec::new()
            } else {
                vec![(Namespace::Value, name)]
            }
        }
        Item::Static(i) => vec![(Namespace::Value, unraw(&i.ident))],
        Item::Struct(i) => {
            let name = unraw(&i.ident);
            if matches!(i.fields, syn::Fields::Unit | syn::Fields::Unnamed(_)) {
                vec![(Namespace::Type, name.clone()), (Namespace::Value, name)]
            } else {
                vec![(Namespace::Type, name)]
            }
        }
        Item::Mod(i) => vec![(Namespace::Type, unraw(&i.ident))],
        Item::Enum(i) => vec![(Namespace::Type, unraw(&i.ident))],
        Item::Union(i) => vec![(Namespace::Type, unraw(&i.ident))],
        Item::Trait(i) => vec![(Namespace::Type, unraw(&i.ident))],
        Item::TraitAlias(i) => vec![(Namespace::Type, unraw(&i.ident))],
        Item::Type(i) => vec![(Namespace::Type, unraw(&i.ident))],
        Item::ExternCrate(i) => {
            let name = i
                .rename
                .as_ref()
                .map(|(_, id)| unraw(id))
                .unwrap_or_else(|| unraw(&i.ident));
            if name == "_" {
                Vec::new()
            } else {
                vec![(Namespace::Type, name)]
            }
        }
        Item::Macro(i) if is_macro_rules_item(item) => i
            .ident
            .as_ref()
            .map(|id| vec![(Namespace::Macro, unraw(id))])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Collect explicitly imported names from a `use` tree into all three Rust
/// namespaces (including `use foo::bar::{self};` binding `bar`), and report
/// whether any glob import (`*`) or non-ASCII identifier appears in the tree.
pub(super) fn collect_use_bindings(
    tree: &UseTree,
    scope: &[String],
    out: &mut BTreeSet<(Vec<String>, Namespace, String)>,
    has_glob: &mut bool,
    has_non_ascii: &mut bool,
) {
    collect_use_bindings_inner(tree, None, scope, out, has_glob, has_non_ascii);
}

fn collect_use_bindings_inner(
    tree: &UseTree,
    parent_ident: Option<&str>,
    scope: &[String],
    out: &mut BTreeSet<(Vec<String>, Namespace, String)>,
    has_glob: &mut bool,
    has_non_ascii: &mut bool,
) {
    match tree {
        UseTree::Path(p) => {
            let seg = unraw(&p.ident);
            collect_use_bindings_inner(&p.tree, Some(&seg), scope, out, has_glob, has_non_ascii);
        }
        UseTree::Group(g) => {
            for sub in &g.items {
                collect_use_bindings_inner(sub, parent_ident, scope, out, has_glob, has_non_ascii);
            }
        }
        UseTree::Name(n) => {
            let name = unraw(&n.ident);
            let bound = if name == "self" {
                parent_ident
                    .filter(|p| !matches!(*p, "self" | "super" | "crate" | "_"))
                    .map(str::to_owned)
            } else if name != "_" {
                Some(name)
            } else {
                None
            };
            if let Some(bound) = bound {
                if !bound.is_ascii() {
                    *has_non_ascii = true;
                }
                for ns in [Namespace::Value, Namespace::Type, Namespace::Macro] {
                    out.insert((scope.to_vec(), ns, bound.clone()));
                }
            }
        }
        UseTree::Rename(r) => {
            let name = unraw(&r.rename);
            if name != "_" {
                if !name.is_ascii() {
                    *has_non_ascii = true;
                }
                for ns in [Namespace::Value, Namespace::Type, Namespace::Macro] {
                    out.insert((scope.to_vec(), ns, name.clone()));
                }
            }
        }
        UseTree::Glob(_) => *has_glob = true,
    }
}

/// Collect imported `(Namespace, name)` bindings from a test-only `Item::Use`
/// without polluting duplicate-declaration checks across namespaces.
pub(super) fn test_use_bindings(tree: &UseTree) -> (Vec<(Namespace, String)>, bool) {
    let mut set = BTreeSet::new();
    let mut has_glob = false;
    let mut has_non_ascii = false;
    collect_use_bindings(tree, &[], &mut set, &mut has_glob, &mut has_non_ascii);
    let bindings = set.into_iter().map(|(_, ns, name)| (ns, name)).collect();
    (bindings, has_glob)
}

/// Recursively collect inner items and nested external `mod` declarations
/// inside a `#[cfg(test)] mod ... { ... }` block.
#[allow(clippy::too_many_arguments)]
pub(super) fn collect_test_mod_inner(
    clean: &str,
    items: &[Item],
    scope: &mut Vec<String>,
    ancestor_path_dirs: &mut Vec<Vec<String>>,
    ancestor_unresolved_path: bool,
    ancestor_cfgs: &mut Vec<(String, String)>,
    sub_path: &mut Vec<String>,
    out: &mut Vec<InnerTestItem>,
    close_offsets: &mut BTreeMap<Vec<String>, usize>,
    mod_counts: &mut BTreeMap<(Vec<String>, String), usize>,
    has_any_macro_rules: &mut bool,
    external_mods: &mut BTreeSet<ExternalModDecl>,
) -> Result<(), String> {
    for item in items {
        let item_attrs = outer_attrs(item);
        let span = item_byte_range(item, item_attrs);
        let text = clean[span.clone()].trim().to_owned();
        let key = item_key(item);
        if is_macro_rules_item(item) {
            *has_any_macro_rules = true;
        }

        let cfg_sig = enclosing_cfg_signature(item_attrs);
        if let Item::Mod(m) = item
            && m.content.is_none()
        {
            let name = unraw(&m.ident);
            let mut effective_cfg = ancestor_cfgs.clone();
            effective_cfg.extend(cfg_sig.clone());
            let (paths, unresolved) = mod_path_attrs(&m.attrs);
            external_mods.insert(ExternalModDecl {
                scope: scope.clone(),
                ancestor_path_dirs: ancestor_path_dirs.clone(),
                name,
                effective_cfg,
                path_attrs: paths,
                has_unresolved_path: ancestor_unresolved_path || unresolved,
                is_test_only: true,
            });
        }
        if let Item::Mod(m) = item
            && let Some((brace, inner)) = &m.content
        {
            let name = unraw(&m.ident);
            let (mod_paths, mod_unres) = mod_path_attrs(&m.attrs);
            let mut seg_opts = vec![name.clone()];
            for p in mod_paths {
                if !seg_opts.contains(&p) {
                    seg_opts.push(p);
                }
            }
            *mod_counts
                .entry((sub_path.clone(), name.clone()))
                .or_insert(0) += 1;
            out.push(InnerTestItem {
                sub_path: sub_path.clone(),
                key,
                namespaces: item_namespaces(item),
                span,
                text,
                is_mod_container: true,
                header_sig: Some(mod_header_sig(clean, m)),
                cfg_sig: cfg_sig.clone(),
            });
            let prev_cfg_len = ancestor_cfgs.len();
            ancestor_cfgs.extend(cfg_sig);
            scope.push(name.clone());
            ancestor_path_dirs.push(seg_opts);
            sub_path.push(name);
            close_offsets
                .entry(sub_path.clone())
                .or_insert(brace.span.close().byte_range().start);
            collect_test_mod_inner(
                clean,
                inner,
                scope,
                ancestor_path_dirs,
                ancestor_unresolved_path || mod_unres,
                ancestor_cfgs,
                sub_path,
                out,
                close_offsets,
                mod_counts,
                has_any_macro_rules,
                external_mods,
            )?;
            sub_path.pop();
            ancestor_path_dirs.pop();
            scope.pop();
            ancestor_cfgs.truncate(prev_cfg_len);
        } else {
            out.push(InnerTestItem {
                sub_path: sub_path.clone(),
                key,
                namespaces: item_namespaces(item),
                span,
                text,
                is_mod_container: false,
                header_sig: None,
                cfg_sig,
            });
        }
    }
    Ok(())
}

pub(super) fn is_macro_rules_item(item: &Item) -> bool {
    matches!(
        item,
        Item::Macro(m)
            if m.ident.is_some()
                && m.mac.path.is_ident("macro_rules")
    )
}

pub(super) fn mod_header_sig(clean: &str, m: &syn::ItemMod) -> String {
    let mut parts = Vec::new();
    for attr in &m.attrs {
        parts.push(clean[attr.span().byte_range()].trim().to_owned());
    }
    if !matches!(m.vis, syn::Visibility::Inherited) {
        let vis = clean[m.vis.span().byte_range()].trim();
        if !vis.is_empty() {
            parts.push(vis.to_owned());
        }
    }
    if m.unsafety.is_some() {
        parts.push("unsafe".into());
    }
    parts.push(format!("mod {}", unraw(&m.ident)));
    parts.join(" ")
}

/// Inspect inside a non-test item (such as a production `fn`, `const`,
/// `static`, or `impl`) for nested `#[test]` / `#[cfg(test)]` items or nested
/// macro invocations carrying test attributes / `include!`.
pub(super) fn nested_test_item_error(
    root: &Item,
    aliases: &BTreeSet<String>,
    local_namespaces: &BTreeSet<String>,
) -> Result<Option<String>, String> {
    struct NestedFinder<'a> {
        root_ptr: *const Item,
        aliases: &'a BTreeSet<String>,
        local_namespaces: &'a BTreeSet<String>,
        err: Option<String>,
        found: Option<String>,
    }
    impl<'ast> Visit<'ast> for NestedFinder<'_> {
        fn visit_item(&mut self, item: &'ast Item) {
            if self.err.is_some() || self.found.is_some() {
                return;
            }
            if !std::ptr::eq(item, self.root_ptr) {
                match classify_attrs(outer_attrs(item), self.aliases, self.local_namespaces) {
                    Ok(ItemClass::TestOnly { .. }) => {
                        self.found = Some(
                            "inline test item nested inside a production function/const/impl cannot be transplanted onto base; move tests to module scope or a dedicated test file".into(),
                        );
                        return;
                    }
                    Ok(ItemClass::AmbiguousMixed(why)) => {
                        self.found = Some(why);
                        return;
                    }
                    Err(e) => {
                        self.err = Some(e);
                        return;
                    }
                    Ok(ItemClass::Production) => {}
                }
                if let Item::Macro(mac) = item {
                    let bad = if is_macro_rules_item(item) {
                        macro_def_may_emit_test_attr(&mac.mac.tokens, self.aliases)
                    } else {
                        super::attrs::path_last_segment(&mac.mac.path) == "include"
                            || macro_invocation_mentions_test(&mac.mac.tokens, self.aliases)
                    };
                    if bad {
                        self.found = Some(
                            "nested macro inside a production item references `#[test]`/`#[cfg(test)]` or `include!`; move tests into a dedicated test file".into(),
                        );
                        return;
                    }
                }
            }
            visit::visit_item(self, item);
        }

        fn visit_impl_item_fn(&mut self, method: &'ast syn::ImplItemFn) {
            if self.err.is_some() || self.found.is_some() {
                return;
            }
            if let Ok(
                ItemClass::TestOnly {
                    is_test_entry: true,
                }
                | ItemClass::AmbiguousMixed(_),
            ) = classify_attrs(&method.attrs, self.aliases, self.local_namespaces)
            {
                self.found = Some(
                    "test attribute on an impl method cannot be safely spliced; move tests into a dedicated test file".into(),
                );
                return;
            }
            visit::visit_impl_item_fn(self, method);
        }
    }

    let mut finder = NestedFinder {
        root_ptr: root as *const Item,
        aliases,
        local_namespaces,
        err: None,
        found: None,
    };
    finder.visit_item(root);
    if let Some(e) = finder.err {
        return Err(e);
    }
    Ok(finder.found)
}
