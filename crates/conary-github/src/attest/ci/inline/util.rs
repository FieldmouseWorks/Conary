//! Lexical prefix stripping, AST key/namespace helpers, and nested test-item
//! inspection for inline Rust negative planning.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, Item, UseTree};

use super::attrs::{
    ItemClass, classify_attrs, enclosing_cfg_signature, macro_def_may_emit_test_attr,
    macro_invocation_mentions_test, mod_path_attrs, unraw,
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

/// Return true if `src` anywhere (including inside `#[cfg(test)] mod`,
/// functions, macro invocation inputs, or files containing `include!`) invokes
/// a macro or carries an attribute whose last path segment is in `targets`.
/// Fails closed (returns `true`) if `src` cannot be parsed as Rust.
pub(crate) fn file_mentions_macro_or_attr(src: &str, targets: &BTreeSet<String>) -> bool {
    let (_, _, clean) = split_leading_prefix(src);
    let Ok(file) = syn::parse_file(clean) else {
        return true;
    };
    struct MentionFinder<'a> {
        targets: &'a BTreeSet<String>,
        found: bool,
    }
    impl<'ast> Visit<'ast> for MentionFinder<'_> {
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            if self.found {
                return;
            }
            if !mac.path.is_ident("macro_rules") {
                let name = super::attrs::path_last_segment(&mac.path);
                if self.targets.contains(&name) {
                    self.found = true;
                    return;
                }
                let mut nested = BTreeSet::new();
                super::attrs::collect_macro_callees(&mac.tokens, &mut nested);
                if nested.iter().any(|c| self.targets.contains(c)) {
                    self.found = true;
                    return;
                }
            }
            visit::visit_macro(self, mac);
        }
        fn visit_attribute(&mut self, attr: &'ast Attribute) {
            if self.found {
                return;
            }
            if meta_mentions_target(&attr.meta, self.targets) {
                self.found = true;
                return;
            }
            visit::visit_attribute(self, attr);
        }
    }
    let mut finder = MentionFinder {
        targets,
        found: false,
    };
    finder.visit_file(&file);
    finder.found
}

fn meta_mentions_target(meta: &syn::Meta, targets: &BTreeSet<String>) -> bool {
    let name = super::attrs::path_last_segment(meta.path());
    if targets.contains(&name) {
        return true;
    }
    if name == "cfg_attr"
        && let syn::Meta::List(list) = meta
    {
        for tt in list.tokens.clone() {
            if let proc_macro2::TokenTree::Ident(id) = tt
                && targets.contains(&unraw(&id))
            {
                return true;
            }
        }
    }
    false
}

/// Scan a build script or build-script helper for any data-dependent or
/// cfg-emitting behavior (including nested `include_str!` / `include_bytes!`,
/// filesystem reads like `std::fs::read_to_string`, `env` / `Command`, stdout
/// printing like `println!`, or macros emitting `mod ...;` / `$m!(...)`).
/// Returns `(literal_included_files, has_unresolved_or_dynamic_dep)`.
pub(crate) fn scan_build_script_file(src: &str) -> (Vec<String>, bool) {
    let (_, _, clean) = split_leading_prefix(src);
    let Ok(ts) = clean.parse::<proc_macro2::TokenStream>() else {
        return (Vec::new(), true);
    };
    let mut included_files = Vec::new();
    let mut unresolved = false;
    scan_build_tokens(&ts, &mut included_files, &mut unresolved);
    if let Ok(file) = syn::parse_file(clean) {
        let empty = BTreeSet::new();
        struct MacroCheck<'a> {
            empty: &'a BTreeSet<String>,
            unresolved: bool,
        }
        impl<'ast> Visit<'ast> for MacroCheck<'_> {
            fn visit_macro(&mut self, mac: &'ast syn::Macro) {
                if mac.path.is_ident("macro_rules")
                    && macro_def_may_emit_test_attr(&mac.tokens, self.empty)
                {
                    self.unresolved = true;
                }
                visit::visit_macro(self, mac);
            }
        }
        let mut mc = MacroCheck {
            empty: &empty,
            unresolved: false,
        };
        mc.visit_file(&file);
        if mc.unresolved {
            unresolved = true;
        }
    } else {
        unresolved = true;
    }
    (included_files, unresolved)
}

fn scan_build_tokens(
    tokens: &proc_macro2::TokenStream,
    included_files: &mut Vec<String>,
    unresolved: &mut bool,
) {
    use proc_macro2::TokenTree;
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        match &tts[i] {
            TokenTree::Ident(id) => {
                let name = unraw(id);
                if matches!(name.as_str(), "include_str" | "include_bytes")
                    && let Some(TokenTree::Punct(bang)) = tts.get(i + 1)
                    && bang.as_char() == '!'
                    && let Some(TokenTree::Group(args)) = tts.get(i + 2)
                {
                    if let Ok(lit) = syn::parse2::<syn::LitStr>(args.stream()) {
                        included_files.push(lit.value());
                    } else {
                        *unresolved = true;
                    }
                } else if matches!(
                    name.as_str(),
                    "fs" | "File"
                        | "OpenOptions"
                        | "read_to_string"
                        | "read_dir"
                        | "Command"
                        | "println"
                        | "print"
                        | "stdout"
                        | "writeln"
                        | "write"
                ) {
                    // Any filesystem read, process invocation, or stdout write
                    // in a build script can read arbitrary repo files and emit
                    // `cargo::rustc-cfg=...` to activate dormant tests.
                    *unresolved = true;
                }
            }
            TokenTree::Literal(lit) => {
                if lit.to_string().contains("rustc-cfg") {
                    *unresolved = true;
                }
            }
            TokenTree::Group(g) => scan_build_tokens(&g.stream(), included_files, unresolved),
            _ => {}
        }
    }
}

/// Extract literal file paths from `include!("...")` (including local and
/// cross-file `use std::include as load;` aliases AND `macro_rules!` wrappers
/// around `include!`), returning `(paths, unresolved_include, parse_ok)`.
/// When `syn::parse_file` fails (e.g. an expression-position `include!`
/// fragment like `{ include!(concat!("more", ".inc")) }`), falls back to a
/// token-stream scan so embedded `include!` invocations are still caught.
pub(crate) fn extract_include_paths(
    src: &str,
    extra_include_names: &BTreeSet<String>,
) -> (Vec<String>, bool, bool) {
    let (_, _, clean) = split_leading_prefix(src);
    let Ok(file) = syn::parse_file(clean) else {
        let mut paths = Vec::new();
        let mut unresolved = false;
        let empty = BTreeSet::new();
        if let Ok(ts) = clean.parse::<proc_macro2::TokenStream>() {
            scan_macro_tokens_for_includes(
                &ts,
                &empty,
                extra_include_names,
                &mut paths,
                &mut unresolved,
            );
        }
        return (paths, unresolved, false);
    };
    let mut aliases = BTreeSet::new();
    let mut local_namespaces = BTreeSet::new();
    super::attrs::collect_file_bindings(&file, &mut aliases, &mut local_namespaces);
    struct IncludeFinder<'a> {
        aliases: &'a BTreeSet<String>,
        extra: &'a BTreeSet<String>,
        paths: Vec<String>,
        unresolved: bool,
    }
    impl<'ast> Visit<'ast> for IncludeFinder<'_> {
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            if mac.path.is_ident("macro_rules") {
                scan_macro_tokens_for_includes(
                    &mac.tokens,
                    self.aliases,
                    self.extra,
                    &mut self.paths,
                    &mut self.unresolved,
                );
                return;
            }
            let name = super::attrs::path_last_segment(&mac.path);
            if name == "include" || self.aliases.contains(&name) || self.extra.contains(&name) {
                if let Ok(lit) = syn::parse2::<syn::LitStr>(mac.tokens.clone()) {
                    self.paths.push(lit.value());
                } else {
                    self.unresolved = true;
                }
            } else {
                // Also recursively inspect arbitrary macro invocation inputs
                // (e.g. `items! { include!("cases.inc"); }` or
                // `items! { #[path = "cases.inc"] mod cases; }`).
                scan_macro_tokens_for_includes(
                    &mac.tokens,
                    self.aliases,
                    self.extra,
                    &mut self.paths,
                    &mut self.unresolved,
                );
            }
            visit::visit_macro(self, mac);
        }
    }
    let mut finder = IncludeFinder {
        aliases: &aliases,
        extra: extra_include_names,
        paths: Vec::new(),
        unresolved: false,
    };
    finder.visit_file(&file);
    (finder.paths, finder.unresolved, true)
}

fn scan_macro_tokens_for_includes(
    tokens: &proc_macro2::TokenStream,
    aliases: &BTreeSet<String>,
    extra: &BTreeSet<String>,
    paths: &mut Vec<String>,
    unresolved: &mut bool,
) {
    use proc_macro2::TokenTree;
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if let (TokenTree::Ident(id), Some(TokenTree::Punct(bang)), Some(TokenTree::Group(args))) =
            (&tts[i], tts.get(i + 1), tts.get(i + 2))
            && bang.as_char() == '!'
        {
            let name = unraw(id);
            if name == "include" || aliases.contains(&name) || extra.contains(&name) {
                if let Ok(lit) = syn::parse2::<syn::LitStr>(args.stream()) {
                    paths.push(lit.value());
                } else {
                    *unresolved = true;
                }
            }
        }
        // Catch `#[path = "..."]` or external `mod <ident>;` inside macro inputs.
        if let TokenTree::Ident(id) = &tts[i]
            && unraw(id) == "mod"
            && let Some(TokenTree::Ident(_)) = tts.get(i + 1)
            && let Some(TokenTree::Punct(p)) = tts.get(i + 2)
            && p.as_char() == ';'
        {
            *unresolved = true;
        }
        if let TokenTree::Group(g) = &tts[i] {
            scan_macro_tokens_for_includes(&g.stream(), aliases, extra, paths, unresolved);
        }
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

/// Normalize `.` and `..` segments in a repository-relative POSIX path so
/// `#[path = "../cases.rs"]` resolves cleanly to its git tree path.
pub(crate) fn normalize_rel_path(path: &str) -> Option<String> {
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

/// Compute candidate paths that an external `mod name;` declaration inside
/// `decl_file` can resolve to under Rust's module path rules (including
/// `#[path = "..."]` on enclosing inline modules, `#[path = "..."]` and
/// `#[cfg_attr(..., path = "...")]` on the declaration itself, and `..`).
pub(crate) fn external_mod_candidate_paths(
    decl_file: &str,
    ext: &super::ExternalModChange,
) -> Result<Vec<String>, String> {
    let base_dir = match decl_file.rsplit_once('/') {
        Some((dir, _)) => dir.to_owned(),
        None => String::new(),
    };
    let file_name = decl_file.rsplit('/').next().unwrap_or(decl_file);
    let stem = file_name.strip_suffix(".rs").unwrap_or(file_name);

    let join = |prefix: &str, sub: &str| -> Option<String> {
        let raw = if prefix.is_empty() {
            sub.to_owned()
        } else {
            format!("{prefix}/{sub}")
        };
        normalize_rel_path(&raw)
    };

    // Only `mod.rs` is unambiguously a directory module root; `lib.rs` and
    // `main.rs` can ALSO be nested submodules (e.g. `src/parent/main.rs` with
    // `src/parent/main/child.rs`), so conservatively check both `<stem>/` and
    // `base_dir` for every file other than `mod.rs`.
    let mut start_dirs = Vec::new();
    if stem == "mod" {
        start_dirs.push(base_dir.clone());
    } else {
        if let Some(d) = join(&base_dir, stem) {
            start_dirs.push(d);
        }
        if !start_dirs.contains(&base_dir) {
            start_dirs.push(base_dir.clone());
        }
    }

    let mut dirs = start_dirs;
    for seg_options in &ext.ancestor_path_dirs {
        let mut next = Vec::new();
        for cur in &dirs {
            for seg in seg_options {
                if let Some(p) = join(cur, seg)
                    && !next.contains(&p)
                {
                    next.push(p);
                }
            }
        }
        // Also allow relative `#[path = "..."]` directly from `base_dir` for
        // inline modules whose `#[path]` replaces the parent directory.
        for seg in seg_options {
            if let Some(p) = join(&base_dir, seg)
                && !next.contains(&p)
            {
                next.push(p);
            }
        }
        if !next.is_empty() {
            dirs = next;
        }
    }

    let mut out = Vec::new();
    if !ext.path_attrs.is_empty() {
        for custom in &ext.path_attrs {
            let mut resolved_any = false;
            for d in &dirs {
                if let Some(p) = join(d, custom) {
                    if !out.contains(&p) {
                        out.push(p);
                    }
                    resolved_any = true;
                }
            }
            if let Some(p) = join(&base_dir, custom) {
                if !out.contains(&p) {
                    out.push(p);
                }
                resolved_any = true;
            }
            if !resolved_any {
                return Err(format!(
                    "{decl_file}: changed `mod {};` has `#[path = \"{custom}\"]` outside repository root",
                    ext.name
                ));
            }
        }
    }
    for d in &dirs {
        for cand in [format!("{}.rs", ext.name), format!("{}/mod.rs", ext.name)] {
            if let Some(p) = join(d, &cand)
                && !out.contains(&p)
            {
                out.push(p);
            }
        }
    }
    Ok(out)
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
