//! Lexical prefix stripping, AST key/namespace helpers, and nested test-item
//! inspection for inline Rust negative planning.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, Item, UseTree};

use super::attrs::{
    ItemClass, classify_attrs, enclosing_cfg_signature, is_test_attr_name,
    macro_def_may_emit_test_attr, macro_invocation_mentions_test, matches_alias, mod_path_attrs,
    tokens_declare_external_mod, unraw,
};
use super::{ExternalModDecl, InnerTestItem, Namespace};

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

pub(super) fn tokens_contain_pound(tokens: &proc_macro2::TokenStream) -> bool {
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

pub(super) fn macro_def_may_forward_items(tokens: &proc_macro2::TokenStream) -> bool {
    use proc_macro2::TokenTree;
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if i >= 2
            && let (
                Some(TokenTree::Punct(dollar)),
                Some(TokenTree::Ident(_)),
                TokenTree::Punct(colon),
                Some(TokenTree::Ident(spec)),
            ) = (tts.get(i - 2), tts.get(i - 1), &tts[i], tts.get(i + 1))
            && dollar.as_char() == '$'
            && colon.as_char() == ':'
            && matches!(
                spec.to_string().as_str(),
                "item" | "tt" | "stmt" | "block" | "meta"
            )
        {
            return true;
        }
        if let TokenTree::Group(g) = &tts[i]
            && macro_def_may_forward_items(&g.stream())
        {
            return true;
        }
    }
    false
}

pub(super) fn tokens_contain_keyword(tokens: &proc_macro2::TokenStream, kw: &str) -> bool {
    use proc_macro2::TokenTree;
    for tt in tokens.clone() {
        match tt {
            TokenTree::Ident(id) if id == kw => return true,
            TokenTree::Group(g) if tokens_contain_keyword(&g.stream(), kw) => return true,
            _ => {}
        }
    }
    false
}

fn tokens_contain_dollar(tokens: &proc_macro2::TokenStream) -> bool {
    use proc_macro2::TokenTree;
    for tt in tokens.clone() {
        match tt {
            TokenTree::Punct(p) if p.as_char() == '$' => return true,
            TokenTree::Group(g) if tokens_contain_dollar(&g.stream()) => return true,
            _ => {}
        }
    }
    false
}

pub(super) fn tokens_have_attr_metavar(tokens: &proc_macro2::TokenStream) -> bool {
    use proc_macro2::{Delimiter, TokenTree};
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if let TokenTree::Punct(p) = &tts[i]
            && p.as_char() == '#'
        {
            let mut next = i + 1;
            if let Some(TokenTree::Punct(bang)) = tts.get(next)
                && bang.as_char() == '!'
            {
                next += 1;
            }
            if let Some(TokenTree::Group(g)) = tts.get(next)
                && g.delimiter() == Delimiter::Bracket
                && tokens_contain_dollar(&g.stream())
            {
                return true;
            }
        }
        if let TokenTree::Group(g) = &tts[i]
            && tokens_have_attr_metavar(&g.stream())
        {
            return true;
        }
    }
    false
}

fn bracket_mentions_activation_attr(
    tokens: &proc_macro2::TokenStream,
    derived_aliases: &BTreeSet<String>,
) -> bool {
    use proc_macro2::TokenTree;
    for tt in tokens.clone() {
        match tt {
            TokenTree::Ident(id) => {
                let s = unraw(&id);
                if is_test_attr_name(&s)
                    || matches!(s.as_str(), "cfg" | "cfg_attr" | "path")
                    || matches_alias(&s, derived_aliases)
                {
                    return true;
                }
            }
            TokenTree::Group(g)
                if bracket_mentions_activation_attr(&g.stream(), derived_aliases) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

pub(super) fn tokens_mention_bare_test_attr(
    tokens: &proc_macro2::TokenStream,
    derived_aliases: &BTreeSet<String>,
) -> bool {
    use proc_macro2::TokenTree;
    for tt in tokens.clone() {
        match tt {
            TokenTree::Ident(id) => {
                let s = unraw(&id);
                if is_test_attr_name(&s) || matches_alias(&s, derived_aliases) {
                    return true;
                }
            }
            TokenTree::Group(g) if tokens_mention_bare_test_attr(&g.stream(), derived_aliases) => {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Return true if a macro invocation's argument tokens contain a syntactically
/// active test/module/import/macro construct (`#[test]`, `#[cfg(...)]`,
/// `#[path = "..."]`, `#[crate::attrs::case]`, `mod cases;`, `use ...`,
/// `include!(...)`, or a nested invocation of a dangerous macro), without
/// matching ordinary identifier arguments like `getter!(path)`.
pub(super) fn tokens_may_contain_test_or_activation(
    tokens: &proc_macro2::TokenStream,
    derived_aliases: &BTreeSet<String>,
    test_names: &BTreeSet<String>,
) -> bool {
    use proc_macro2::{Delimiter, TokenTree};
    if tokens_declare_external_mod(tokens) {
        return true;
    }
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        match &tts[i] {
            TokenTree::Punct(p) if p.as_char() == '#' => {
                let mut next = i + 1;
                if let Some(TokenTree::Punct(bang)) = tts.get(next)
                    && bang.as_char() == '!'
                {
                    next += 1;
                }
                if let Some(TokenTree::Group(g)) = tts.get(next)
                    && g.delimiter() == Delimiter::Bracket
                    && bracket_mentions_activation_attr(&g.stream(), derived_aliases)
                {
                    return true;
                }
            }
            TokenTree::Ident(id) => {
                if id == "use" {
                    return true;
                }
                if let (Some(TokenTree::Punct(bang)), Some(TokenTree::Group(_))) =
                    (tts.get(i + 1), tts.get(i + 2))
                    && bang.as_char() == '!'
                {
                    let name = unraw(id);
                    if name == "include"
                        || matches_alias(&name, derived_aliases)
                        || matches_alias(&name, test_names)
                    {
                        return true;
                    }
                }
            }
            TokenTree::Group(g)
                if tokens_may_contain_test_or_activation(
                    &g.stream(),
                    derived_aliases,
                    test_names,
                ) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

pub(super) fn scan_macro_def_reexports(
    tokens: &proc_macro2::TokenStream,
    renames: &mut Vec<(String, String)>,
    wildcard_aliases: &mut BTreeSet<String>,
    has_dynamic_alias: &mut bool,
    mentions_binding_kw: &mut bool,
    has_as_in_expansion: &mut bool,
) {
    use proc_macro2::TokenTree;
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    let mut found_arrow = false;
    let mut i = 0;
    while i < tts.len() {
        if let (TokenTree::Punct(eq), Some(TokenTree::Punct(gt)), Some(TokenTree::Group(expansion))) =
            (&tts[i], tts.get(i + 1), tts.get(i + 2))
            && eq.as_char() == '='
            && gt.as_char() == '>'
        {
            found_arrow = true;
            scan_use_tokens(
                &expansion.stream(),
                false,
                false,
                true,
                renames,
                wildcard_aliases,
                has_dynamic_alias,
                mentions_binding_kw,
                has_as_in_expansion,
            );
            i += 3;
            continue;
        }
        i += 1;
    }
    if !found_arrow {
        scan_use_tokens(
            tokens,
            false,
            false,
            true,
            renames,
            wildcard_aliases,
            has_dynamic_alias,
            mentions_binding_kw,
            has_as_in_expansion,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn scan_use_tokens(
    tokens: &proc_macro2::TokenStream,
    mut in_use: bool,
    in_use_brace: bool,
    is_macro_def: bool,
    renames: &mut Vec<(String, String)>,
    wildcard_aliases: &mut BTreeSet<String>,
    has_dynamic_alias: &mut bool,
    mentions_binding_kw: &mut bool,
    has_as_in_expansion: &mut bool,
) {
    use proc_macro2::{Delimiter, TokenTree};
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    let mut use_saw_ident = in_use_brace;
    for i in 0..tts.len() {
        match &tts[i] {
            TokenTree::Punct(p) => {
                if p.as_char() == ';' {
                    if in_use && !use_saw_ident {
                        *has_dynamic_alias = true;
                    }
                    in_use = false;
                    use_saw_ident = false;
                } else if in_use && !in_use_brace && p.as_char() == ',' {
                    // Comma outside `{ ... }` inside `use` (e.g.
                    // `bind!(use, std::prelude::v1::test, case)`) indicates a
                    // split macro import.
                    *has_dynamic_alias = true;
                } else if is_macro_def && in_use && p.as_char() == '$' {
                    // `$m as concrete_alias` is tracked precisely via
                    // `wildcard_aliases`; any other metavariable or repetition
                    // inside `use ...;` (such as `pub use $($p)*;` or
                    // `pub use ... as $a;`) can synthesize arbitrary aliases.
                    let is_fixed_alias_metavar = matches!(
                        (tts.get(i + 1), tts.get(i + 2), tts.get(i + 3)),
                        (
                            Some(TokenTree::Ident(_)),
                            Some(TokenTree::Ident(as_kw)),
                            Some(TokenTree::Ident(alias)),
                        ) if as_kw == "as" && unraw(alias) != "_"
                    );
                    if !is_fixed_alias_metavar {
                        *has_dynamic_alias = true;
                    }
                }
            }
            TokenTree::Ident(id) => {
                if id == "use" || id == "mod" || id == "extern" {
                    *mentions_binding_kw = true;
                }
                if id == "as" {
                    *has_as_in_expansion = true;
                }
                if id == "use" {
                    if in_use {
                        *has_dynamic_alias = true;
                    }
                    in_use = true;
                    use_saw_ident = false;
                } else if in_use && id == "as" {
                    // Strictly inside `use ...;`: extract `orig as alias`,
                    // `$m as alias`, or `... as $alias` without misclassifying
                    // expression casts like `x as usize` or `$x as $ty`.
                    match tts.get(i + 1) {
                        Some(TokenTree::Ident(alias)) => {
                            let a = unraw(alias);
                            if a != "_" {
                                if is_macro_def
                                    && i >= 2
                                    && matches!(tts.get(i - 2), Some(TokenTree::Punct(p)) if p.as_char() == '$')
                                {
                                    wildcard_aliases.insert(a);
                                } else if i >= 1
                                    && let Some(TokenTree::Ident(orig)) = tts.get(i - 1)
                                {
                                    renames.push((unraw(orig), a));
                                } else if is_macro_def {
                                    wildcard_aliases.insert(a);
                                }
                            }
                        }
                        Some(TokenTree::Punct(p)) if is_macro_def && p.as_char() == '$' => {
                            *has_dynamic_alias = true;
                        }
                        _ => {}
                    }
                } else if in_use {
                    use_saw_ident = true;
                }
            }
            TokenTree::Group(g) => {
                let child_in_use_brace = in_use && g.delimiter() == Delimiter::Brace;
                let child_in_use = child_in_use_brace
                    || (in_use
                        && is_macro_def
                        && i >= 1
                        && matches!(tts.get(i - 1), Some(TokenTree::Punct(p)) if p.as_char() == '$'));
                if child_in_use_brace {
                    use_saw_ident = true;
                }
                scan_use_tokens(
                    &g.stream(),
                    child_in_use,
                    child_in_use_brace,
                    is_macro_def,
                    renames,
                    wildcard_aliases,
                    has_dynamic_alias,
                    mentions_binding_kw,
                    has_as_in_expansion,
                );
            }
            TokenTree::Literal(_) => {}
        }
    }
    // A `use` fragment without a terminating `;` (e.g.
    // `bind!(use std::prelude::v1::test)` where `bind!` appends `as case;`)
    // can assemble an arbitrary alias across macro definition and invocation.
    if in_use && !in_use_brace {
        *has_dynamic_alias = true;
    }
}
