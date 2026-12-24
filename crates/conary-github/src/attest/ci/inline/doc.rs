//! Rust doctest and `#[doc = include_str!(...)]` analysis for negative-run
//! planning.

use std::collections::{BTreeMap, BTreeSet};

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, Item};

use super::attrs::{enclosing_cfg_signature, matches_alias, path_last_segment, unraw};
use super::util::{outer_attrs, split_leading_prefix};

/// Collect canonical signatures of all Rust doc-comment blocks (`///`, `//!`,
/// `/** */`, `#[doc = "..."]`, `#[doc = include_str!(...)]`, and `cfg_attr`
/// docs) in `file` that contain Markdown code fences (`` ``` `` or `~~~`),
/// 4-column indented code lines, or non-literal doc expressions — i.e., blocks
/// that `rustdoc --test` may execute as doctests. Includes enclosing `#[cfg]`
/// stacks so removing `#[cfg(any())]` from a documented item/variant is caught.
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
            let prev = self.cfg_stack.len();
            self.cfg_stack.extend(enclosing_cfg_signature(&v.attrs));
            visit::visit_variant(self, v);
            self.cfg_stack.truncate(prev);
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
    // Any Markdown code fence anywhere on the line (regardless of enclosing
    // blockquotes `>`, bullet lists `-`/`*`/`+`, or ordered lists `1.`).
    if line.contains("```") || line.contains("~~~") {
        return true;
    }
    // Check CommonMark 4-column indentation (expanding `\t` to the next
    // multiple of 4) both on the raw line and after stripping any sequence of
    // Markdown container prefixes (`>`, `-`, `*`, `+`, `1.`, `1)`).
    if leading_columns(line) >= 4 {
        return true;
    }
    let mut cur = line;
    loop {
        let trimmed = cur.trim_start_matches([' ', '\t']);
        if let Some(rest) = trimmed.strip_prefix('>') {
            let rest = rest.strip_prefix(' ').unwrap_or(rest);
            if leading_columns(rest) >= 4 {
                return true;
            }
            cur = rest;
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
            .or_else(|| trimmed.strip_prefix("-\t"))
            .or_else(|| trimmed.strip_prefix("*\t"))
            .or_else(|| trimmed.strip_prefix("+\t"))
        {
            if leading_columns(rest) >= 4 {
                return true;
            }
            cur = rest;
            continue;
        }
        let digit_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digit_len > 0 {
            let after_digits = &trimmed[digit_len..];
            if let Some(rest) = after_digits
                .strip_prefix(". ")
                .or_else(|| after_digits.strip_prefix(") "))
                .or_else(|| after_digits.strip_prefix(".\t"))
                .or_else(|| after_digits.strip_prefix(")\t"))
            {
                if leading_columns(rest) >= 4 {
                    return true;
                }
                cur = rest;
                continue;
            }
        }
        break;
    }
    false
}

fn leading_columns(s: &str) -> usize {
    let mut col = 0;
    for b in s.bytes() {
        match b {
            b' ' => col += 1,
            b'\t' => col += 4 - (col % 4),
            _ => break,
        }
    }
    col
}

/// Extract literal file paths referenced via `#[doc = include_str!("...")]`
/// (including cross-file `include_str` aliases and `macro_rules!` bodies)
/// across a Rust source file. Returns `(paths, has_unresolved_doc_include)`.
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
                        let mname = path_last_segment(&m.mac.path);
                        if matches_alias(&mname, self.wrappers) {
                            self.unresolved = true;
                        } else if mname == "include_str" || matches_alias(&mname, self.names) {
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
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            if super::tokens::tokens_contain_keyword(&mac.tokens, "doc") {
                let (paths, unres) = super::scan::extract_data_include_paths(
                    &mac.tokens.to_string(),
                    self.names,
                    self.wrappers,
                );
                self.paths.extend(paths);
                if unres || macro_tokens_have_dynamic_doc(&mac.tokens) {
                    self.unresolved = true;
                }
            }
            visit::visit_macro(self, mac);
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

fn macro_tokens_have_dynamic_doc(tokens: &proc_macro2::TokenStream) -> bool {
    use proc_macro2::TokenTree;
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if let (TokenTree::Ident(id), Some(TokenTree::Punct(eq)), Some(rhs)) =
            (&tts[i], tts.get(i + 1), tts.get(i + 2))
            && unraw(id) == "doc"
            && eq.as_char() == '='
            && !matches!(rhs, TokenTree::Literal(_))
            && matches!(rhs, TokenTree::Punct(p) if p.as_char() == '$')
        {
            return true;
        }
        if let TokenTree::Group(g) = &tts[i]
            && macro_tokens_have_dynamic_doc(&g.stream())
        {
            return true;
        }
    }
    false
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

/// Return true if a `macro_rules!` body (or macro token stream) may emit an
/// executable Rust doctest: contains keyword `doc` alongside either a string
/// literal with a Markdown code fence or 4-column indented line, a dynamic
/// `doc = $metavar`, or `include_str`.
pub(super) fn macro_tokens_may_emit_doctest(tokens: &proc_macro2::TokenStream) -> bool {
    if !super::tokens::tokens_contain_keyword(tokens, "doc") {
        return false;
    }
    if macro_tokens_have_dynamic_doc(tokens)
        || super::tokens::tokens_contain_keyword(tokens, "include_str")
    {
        return true;
    }
    tokens_have_doctest_literal(tokens)
}

fn tokens_have_doctest_literal(tokens: &proc_macro2::TokenStream) -> bool {
    use proc_macro2::TokenTree;
    for tt in tokens.clone() {
        match tt {
            TokenTree::Literal(lit) => {
                if let Ok(s) = syn::parse2::<syn::LitStr>(TokenTree::Literal(lit).into())
                    && s.value().lines().any(line_may_start_doctest)
                {
                    return true;
                }
            }
            TokenTree::Group(g) if tokens_have_doctest_literal(&g.stream()) => return true,
            _ => {}
        }
    }
    false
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
