//! Source scanning helpers for inline Rust negative planning:
//! - macro/attribute mention scanning (`file_mentions_macro_or_attr`)
//! - build-script data/IO scanning (`scan_build_script_file`)
//! - `include!(...)` extraction with token-stream fallback (`extract_include_paths`)
//! - external `mod` candidate path generation (`external_mod_candidate_paths`)

use std::collections::BTreeSet;

use syn::Attribute;
use syn::visit::{self, Visit};

use super::attrs::{
    collect_token_attr_names, enclosing_cfg_signature, macro_def_may_emit_test_attr, matches_alias,
    mod_path_attrs, path_last_segment, tokens_declare_external_mod, unraw,
};
use super::tokens::{
    collect_macro_callees, is_dynamic_macro_bang, tokens_contain_standalone_bang,
    tokens_contain_unresolved_include_ident, tokens_have_unresolved_include_ref,
};
use super::util::split_leading_prefix;

/// Return true if `src` anywhere (including inside `#[cfg(test)] mod`,
/// functions, macro invocation inputs, or files containing `include!`) invokes
/// a macro or carries an attribute whose path mentions any identifier in
/// `targets`. Fails closed (returns `true`) if `src` cannot be parsed as Rust.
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
        fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
            if self.found {
                return;
            }
            // Skip `macro_rules! name { ... }` definitions (ident is Some),
            // but inspect invocations named `macro_rules!(...)` (ident is None).
            if item.mac.path.is_ident("macro_rules") && item.ident.is_some() {
                return;
            }
            self.check_macro(&item.mac);
        }
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            if self.found {
                return;
            }
            if !mac.path.is_ident("macro_rules") {
                self.check_macro(mac);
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
        fn visit_item(&mut self, item: &'ast syn::Item) {
            if self.found {
                return;
            }
            if let syn::Item::Verbatim(tokens) = item {
                let mut nested = BTreeSet::new();
                collect_macro_callees(tokens, &mut nested);
                collect_token_attr_names(tokens, &mut nested);
                if nested.iter().any(|c| matches_alias(c, self.targets)) {
                    self.found = true;
                }
            } else {
                visit::visit_item(self, item);
            }
        }
    }
    impl MentionFinder<'_> {
        fn check_macro(&mut self, mac: &syn::Macro) {
            if mac
                .path
                .segments
                .iter()
                .any(|seg| matches_alias(&unraw(&seg.ident), self.targets))
            {
                self.found = true;
                return;
            }
            let mut nested = BTreeSet::new();
            collect_macro_callees(&mac.tokens, &mut nested);
            collect_token_attr_names(&mac.tokens, &mut nested);
            if nested.iter().any(|c| matches_alias(c, self.targets)) {
                self.found = true;
            }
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
    if meta
        .path()
        .segments
        .iter()
        .any(|seg| matches_alias(&unraw(&seg.ident), targets))
    {
        return true;
    }
    if path_last_segment(meta.path()) == "cfg_attr"
        && let syn::Meta::List(list) = meta
    {
        let mut names = BTreeSet::new();
        collect_token_attr_names(&list.tokens, &mut names);
        if names.iter().any(|n| matches_alias(n, targets)) {
            return true;
        }
    }
    false
}

/// Scan a build script or build-script helper for any data-dependent or
/// cfg-emitting behavior (including nested `include_str!` / `include_bytes!`,
/// filesystem reads like `std::fs::read_to_string`, `env` / `Command`, dynamic
/// stdout printing like `println!`, or macros emitting `mod ...;` / `$m!(...)`).
/// Ordinary static `println!("cargo::rerun-if-changed=...")` directives are
/// permitted so unrelated production edits do not fail closed.
/// Returns `(literal_included_files, has_unresolved_or_dynamic_dep)`.
pub(crate) fn scan_build_script_file(
    src: &str,
    extra_data_include_names: &BTreeSet<String>,
    extra_data_wrapper_names: &BTreeSet<String>,
) -> (Vec<String>, bool) {
    let (_, _, clean) = split_leading_prefix(src);
    let Ok(ts) = clean.parse::<proc_macro2::TokenStream>() else {
        return (Vec::new(), true);
    };
    let mut data_names: BTreeSet<String> = ["include_str".to_owned(), "include_bytes".to_owned()]
        .into_iter()
        .chain(extra_data_include_names.iter().cloned())
        .collect();
    let mut wrapper_names = extra_data_wrapper_names.clone();
    let mut pairs = Vec::new();
    collect_as_pairs(&ts, &mut pairs);
    loop {
        let mut changed = false;
        for (orig, alias) in &pairs {
            if matches_alias(orig, &data_names) && data_names.insert(alias.clone()) {
                changed = true;
            }
            if matches_alias(orig, &wrapper_names) && wrapper_names.insert(alias.clone()) {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let mut included_files = Vec::new();
    let mut unresolved = false;
    scan_build_tokens(
        &ts,
        &data_names,
        &wrapper_names,
        &mut included_files,
        &mut unresolved,
    );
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
    data_names: &BTreeSet<String>,
    wrapper_names: &BTreeSet<String>,
    included_files: &mut Vec<String>,
    unresolved: &mut bool,
) {
    use proc_macro2::TokenTree;
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        match &tts[i] {
            TokenTree::Ident(id) => {
                let name = unraw(id);
                if matches_alias(&name, wrapper_names)
                    && let Some(TokenTree::Punct(bang)) = tts.get(i + 1)
                    && bang.as_char() == '!'
                    && let Some(TokenTree::Group(_)) = tts.get(i + 2)
                {
                    *unresolved = true;
                } else if matches_alias(&name, data_names)
                    && let Some(TokenTree::Punct(bang)) = tts.get(i + 1)
                    && bang.as_char() == '!'
                    && let Some(TokenTree::Group(args)) = tts.get(i + 2)
                {
                    if let Ok(lit) = syn::parse2::<syn::LitStr>(args.stream()) {
                        included_files.push(lit.value());
                    } else {
                        *unresolved = true;
                    }
                } else if matches!(name.as_str(), "println" | "print")
                    && let Some(TokenTree::Punct(bang)) = tts.get(i + 1)
                    && bang.as_char() == '!'
                    && let Some(TokenTree::Group(args)) = tts.get(i + 2)
                {
                    // Allow ordinary static Cargo directives such as
                    // `println!("cargo::rerun-if-changed=build.rs")` without
                    // format placeholders; fail closed on dynamic prints or
                    // any `rustc-cfg` / `rustc-env` directive.
                    let is_safe_static_directive = syn::parse2::<syn::LitStr>(args.stream())
                        .is_ok_and(|lit| {
                            let s = lit.value();
                            !s.contains('{')
                                && !s.contains('\n')
                                && !s.contains('\r')
                                && !s.contains("rustc-cfg")
                                && !s.contains("rustc-env")
                                && (s.starts_with("cargo:rerun-if-")
                                    || s.starts_with("cargo::rerun-if-")
                                    || s.starts_with("cargo:rustc-link-")
                                    || s.starts_with("cargo::rustc-link-"))
                        });
                    if !is_safe_static_directive {
                        *unresolved = true;
                    }
                } else if matches!(
                    name.as_str(),
                    "fs" | "File"
                        | "OpenOptions"
                        | "read_to_string"
                        | "read_dir"
                        | "Command"
                        | "stdout"
                        | "writeln"
                        | "write"
                ) {
                    *unresolved = true;
                }
            }
            TokenTree::Literal(lit) => {
                if lit.to_string().contains("rustc-cfg") {
                    *unresolved = true;
                }
            }
            TokenTree::Group(g) => scan_build_tokens(
                &g.stream(),
                data_names,
                wrapper_names,
                included_files,
                unresolved,
            ),
            _ => {}
        }
    }
}

/// Extract literal file paths from compile-time fixture macros
/// (`include_str!("...")` / `include_bytes!("...")`, including local and
/// cross-file direct `as` aliases). Invoking a cross-file wrapper macro around
/// `include_str!`/`include_bytes!` (which can transform path arguments via
/// `concat!`) sets `unresolved = true`.
pub(crate) fn extract_data_include_paths(
    src: &str,
    extra_data_include_names: &BTreeSet<String>,
    extra_data_wrapper_names: &BTreeSet<String>,
) -> (Vec<String>, bool) {
    let (_, _, clean) = split_leading_prefix(src);
    let Ok(ts) = clean.parse::<proc_macro2::TokenStream>() else {
        return (Vec::new(), false);
    };
    let mut aliases: BTreeSet<String> = ["include_str".to_owned(), "include_bytes".to_owned()]
        .into_iter()
        .chain(extra_data_include_names.iter().cloned())
        .collect();
    let mut wrappers = extra_data_wrapper_names.clone();
    let mut pairs = Vec::new();
    collect_as_pairs(&ts, &mut pairs);
    loop {
        let mut changed = false;
        for (orig, alias) in &pairs {
            if matches_alias(orig, &aliases) && aliases.insert(alias.clone()) {
                changed = true;
            }
            if matches_alias(orig, &wrappers) && wrappers.insert(alias.clone()) {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let mut paths = Vec::new();
    let mut unresolved = false;
    scan_data_include_tokens(&ts, &aliases, &wrappers, &mut paths, &mut unresolved);
    (paths, unresolved)
}

fn scan_data_include_tokens(
    tokens: &proc_macro2::TokenStream,
    names: &BTreeSet<String>,
    wrappers: &BTreeSet<String>,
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
            let callee = unraw(id);
            if matches_alias(&callee, wrappers) {
                *unresolved = true;
            } else if matches_alias(&callee, names) {
                if let Ok(lit) = syn::parse2::<syn::LitStr>(args.stream()) {
                    paths.push(lit.value());
                } else {
                    *unresolved = true;
                }
            }
        }
        if let TokenTree::Group(g) = &tts[i] {
            scan_data_include_tokens(&g.stream(), names, wrappers, paths, unresolved);
        }
    }
}

/// Extract literal file paths from compile-time `include_str!`/`include_bytes!`
/// appearing ONLY inside production (non-`#[cfg(test)]`, non-`#[test]`) items
/// so inline test fixtures (`#[test] fn t() { include_str!("../tests/...") }`)
/// are not misclassified as production data inputs. Falls back to token-stream
/// scanning for expression fragments that don't parse as a full `syn::File`.
pub(crate) fn extract_prod_data_include_paths(
    src: &str,
    extra_data_include_names: &BTreeSet<String>,
    extra_data_wrapper_names: &BTreeSet<String>,
) -> (Vec<String>, bool) {
    let (_, _, clean) = split_leading_prefix(src);
    let Ok(file) = syn::parse_file(clean) else {
        return extract_data_include_paths(src, extra_data_include_names, extra_data_wrapper_names);
    };
    let mut aliases: BTreeSet<String> = ["include_str".to_owned(), "include_bytes".to_owned()]
        .into_iter()
        .chain(extra_data_include_names.iter().cloned())
        .collect();
    let mut wrappers = extra_data_wrapper_names.clone();
    if let Ok(ts) = clean.parse::<proc_macro2::TokenStream>() {
        let mut pairs = Vec::new();
        collect_as_pairs(&ts, &mut pairs);
        loop {
            let mut changed = false;
            for (orig, alias) in &pairs {
                if matches_alias(orig, &aliases) && aliases.insert(alias.clone()) {
                    changed = true;
                }
                if matches_alias(orig, &wrappers) && wrappers.insert(alias.clone()) {
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }
    let empty = BTreeSet::new();
    if matches!(
        super::attrs::classify_attrs(&file.attrs, &empty, &empty),
        Ok(super::attrs::ItemClass::TestOnly { .. })
    ) {
        return (Vec::new(), false);
    }
    struct ProdDataFinder<'a> {
        names: &'a BTreeSet<String>,
        wrappers: &'a BTreeSet<String>,
        paths: Vec<String>,
        unresolved: bool,
    }
    impl<'ast> Visit<'ast> for ProdDataFinder<'_> {
        fn visit_item(&mut self, i: &'ast syn::Item) {
            let empty = BTreeSet::new();
            let attrs = super::util::outer_attrs(i);
            if matches!(
                super::attrs::classify_attrs(attrs, &empty, &empty),
                Ok(super::attrs::ItemClass::TestOnly { .. })
            ) {
                return;
            }
            visit::visit_item(self, i);
        }
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            let name = path_last_segment(&mac.path);
            if matches_alias(&name, self.wrappers) {
                self.unresolved = true;
            } else if matches_alias(&name, self.names) {
                if let Ok(lit) = syn::parse2::<syn::LitStr>(mac.tokens.clone()) {
                    self.paths.push(lit.value());
                } else {
                    self.unresolved = true;
                }
            } else {
                scan_data_include_tokens(
                    &mac.tokens,
                    self.names,
                    self.wrappers,
                    &mut self.paths,
                    &mut self.unresolved,
                );
            }
            visit::visit_macro(self, mac);
        }
    }
    let mut finder = ProdDataFinder {
        names: &aliases,
        wrappers: &wrappers,
        paths: Vec::new(),
        unresolved: false,
    };
    finder.visit_file(&file);
    (finder.paths, finder.unresolved)
}

/// Extract literal file paths from `include!("...")` (including local and
/// cross-file `use std::include as load;` aliases AND `macro_rules!` wrappers
/// around `include!`), returning `(paths, unresolved_include, parse_ok)`.
/// When `syn::parse_file` fails (e.g. an expression-position `include!`
/// fragment like `{ use std::include as load; load!(concat!("more", ".inc")) }`),
/// falls back to a token-stream scan that also resolves local `as` aliases.
pub(crate) fn extract_include_paths(
    src: &str,
    extra_include_names: &BTreeSet<String>,
    extra_include_wrappers: &BTreeSet<String>,
) -> (Vec<String>, bool, bool) {
    let (_, _, clean) = split_leading_prefix(src);
    let Ok(file) = syn::parse_file(clean) else {
        let mut paths = Vec::new();
        let mut unresolved = false;
        let mut local_aliases = BTreeSet::new();
        if let Ok(ts) = clean.parse::<proc_macro2::TokenStream>() {
            collect_token_include_aliases(&ts, extra_include_names, &mut local_aliases);
            scan_macro_tokens_for_includes(
                &ts,
                true,
                &local_aliases,
                extra_include_names,
                extra_include_wrappers,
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
        wrappers: &'a BTreeSet<String>,
        paths: Vec<String>,
        unresolved: bool,
    }
    impl<'ast> Visit<'ast> for IncludeFinder<'_> {
        fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
            let mac = &item.mac;
            if mac.path.is_ident("macro_rules") && item.ident.is_some() {
                scan_macro_def_for_includes(
                    &mac.tokens,
                    self.aliases,
                    self.extra,
                    self.wrappers,
                    &mut self.paths,
                    &mut self.unresolved,
                );
                return;
            }
            let name = path_last_segment(&mac.path);
            if matches_alias(&name, self.wrappers) {
                // Wrapper macros (e.g. `macro_rules! wrap { ("cases") => { include!("cases.inc"); }; }`)
                // can transform or replace their path argument relative to the
                // invocation site; fail closed instead of trusting the argument.
                self.unresolved = true;
                return;
            }
            if name == "include"
                || matches_alias(&name, self.aliases)
                || matches_alias(&name, self.extra)
            {
                if let Ok(lit) = syn::parse2::<syn::LitStr>(mac.tokens.clone()) {
                    self.paths.push(lit.value());
                } else {
                    self.unresolved = true;
                }
            } else {
                if tokens_contain_standalone_bang(&mac.tokens)
                    || tokens_contain_unresolved_include_ident(
                        &mac.tokens,
                        self.aliases,
                        self.extra,
                    )
                    || tokens_contain_unresolved_include_ident(
                        &mac.tokens,
                        self.aliases,
                        self.wrappers,
                    )
                {
                    self.unresolved = true;
                }
                scan_macro_tokens_for_includes(
                    &mac.tokens,
                    true,
                    self.aliases,
                    self.extra,
                    self.wrappers,
                    &mut self.paths,
                    &mut self.unresolved,
                );
            }
        }

        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            if mac.path.is_ident("macro_rules") {
                scan_macro_def_for_includes(
                    &mac.tokens,
                    self.aliases,
                    self.extra,
                    self.wrappers,
                    &mut self.paths,
                    &mut self.unresolved,
                );
                return;
            }
            let name = path_last_segment(&mac.path);
            if matches_alias(&name, self.wrappers) {
                self.unresolved = true;
            } else if name == "include"
                || matches_alias(&name, self.aliases)
                || matches_alias(&name, self.extra)
            {
                if let Ok(lit) = syn::parse2::<syn::LitStr>(mac.tokens.clone()) {
                    self.paths.push(lit.value());
                } else {
                    self.unresolved = true;
                }
            } else {
                // Non-item macro calls (such as `format!("{}", include)` inside
                // function bodies) cannot register module-scope tests; only
                // inspect them for explicit nested `include!(...)` or dynamic
                // `$m!(...)` calls rather than bare variable names.
                scan_macro_tokens_for_includes(
                    &mac.tokens,
                    false,
                    self.aliases,
                    self.extra,
                    self.wrappers,
                    &mut self.paths,
                    &mut self.unresolved,
                );
            }
            visit::visit_macro(self, mac);
        }

        fn visit_item(&mut self, item: &'ast syn::Item) {
            if let syn::Item::Verbatim(tokens) = item {
                scan_macro_tokens_for_includes(
                    tokens,
                    true,
                    self.aliases,
                    self.extra,
                    self.wrappers,
                    &mut self.paths,
                    &mut self.unresolved,
                );
            } else {
                visit::visit_item(self, item);
            }
        }
    }
    let mut finder = IncludeFinder {
        aliases: &aliases,
        extra: extra_include_names,
        wrappers: extra_include_wrappers,
        paths: Vec::new(),
        unresolved: false,
    };
    finder.visit_file(&file);
    (finder.paths, finder.unresolved, true)
}

fn collect_token_include_aliases(
    tokens: &proc_macro2::TokenStream,
    extra: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    let mut pairs = Vec::new();
    collect_as_pairs(tokens, &mut pairs);
    loop {
        let mut changed = false;
        for (orig, alias) in &pairs {
            if (orig == "include" || matches_alias(orig, extra) || matches_alias(orig, out))
                && out.insert(alias.clone())
            {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

fn collect_as_pairs(tokens: &proc_macro2::TokenStream, pairs: &mut Vec<(String, String)>) {
    use proc_macro2::TokenTree;
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if let (TokenTree::Ident(orig), Some(TokenTree::Ident(kw)), Some(TokenTree::Ident(alias))) =
            (&tts[i], tts.get(i + 1), tts.get(i + 2))
            && unraw(kw) == "as"
        {
            let a = unraw(alias);
            if a != "_" {
                pairs.push((unraw(orig), a));
            }
        }
        if let TokenTree::Group(g) = &tts[i] {
            collect_as_pairs(&g.stream(), pairs);
        }
    }
}

fn scan_macro_def_for_includes(
    tokens: &proc_macro2::TokenStream,
    aliases: &BTreeSet<String>,
    extra: &BTreeSet<String>,
    wrappers: &BTreeSet<String>,
    paths: &mut Vec<String>,
    unresolved: &mut bool,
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
            if tokens_contain_standalone_bang(&expansion.stream()) {
                *unresolved = true;
            }
            scan_macro_tokens_for_includes(
                &expansion.stream(),
                true,
                aliases,
                extra,
                wrappers,
                paths,
                unresolved,
            );
            i += 3;
            continue;
        }
        i += 1;
    }
    if !found_arrow {
        scan_macro_tokens_for_includes(tokens, true, aliases, extra, wrappers, paths, unresolved);
    }
}

fn scan_macro_tokens_for_includes(
    tokens: &proc_macro2::TokenStream,
    check_unresolved_ident: bool,
    aliases: &BTreeSet<String>,
    extra: &BTreeSet<String>,
    wrappers: &BTreeSet<String>,
    paths: &mut Vec<String>,
    unresolved: &mut bool,
) {
    use proc_macro2::TokenTree;
    if tokens_declare_external_mod(tokens)
        || (check_unresolved_ident
            && (tokens_have_unresolved_include_ref(tokens, aliases, extra)
                || tokens_have_unresolved_include_ref(tokens, aliases, wrappers)))
    {
        *unresolved = true;
    }
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if let (TokenTree::Ident(id), Some(TokenTree::Punct(bang))) = (&tts[i], tts.get(i + 1))
            && bang.as_char() == '!'
        {
            let name = unraw(id);
            if matches_alias(&name, wrappers) {
                *unresolved = true;
            } else if name == "include"
                || matches_alias(&name, aliases)
                || matches_alias(&name, extra)
            {
                if let Some(TokenTree::Group(args)) = tts.get(i + 2)
                    && let Ok(lit) = syn::parse2::<syn::LitStr>(args.stream())
                {
                    paths.push(lit.value());
                } else {
                    // Catches `include!(concat!(...))`, `include!$args`,
                    // and split `inc!(include!)`.
                    *unresolved = true;
                }
            }
        }
        // Catch metavariable macro dispatch (`$name!("cases.inc")`,
        // `$m!$args`, `$($p)...*!("cases.inc")`).
        if is_dynamic_macro_bang(&tts, i) {
            *unresolved = true;
        }
        if let TokenTree::Group(g) = &tts[i] {
            scan_macro_tokens_for_includes(
                &g.stream(),
                check_unresolved_ident,
                aliases,
                extra,
                wrappers,
                paths,
                unresolved,
            );
        }
    }
}

/// Extract all external `mod name;` declarations from an arbitrary `.rs` file
/// purely from its `Item::Mod` AST structure (independent of test-attribute
/// classification, so files with aliased test attributes still discover all
/// external modules). Returns `Err` if the file cannot be parsed or contains an
/// unresolvable non-literal `#[path = ...]` attribute.
pub(crate) fn extract_external_mods(src: &str) -> Result<Vec<super::ExternalModChange>, String> {
    let (_, _, clean) = split_leading_prefix(src);
    let Ok(file) = syn::parse_file(clean) else {
        // Non-item Rust fragments (e.g. expression-position `include!` chunks)
        // or non-Rust fixture files carrying a `.rs` extension: fall back to a
        // token-stream scan and only fail closed if the tokens mention an
        // external `mod ...;` declaration.
        let Ok(ts) = clean.parse::<proc_macro2::TokenStream>() else {
            return Ok(Vec::new());
        };
        if tokens_declare_external_mod(&ts) {
            return Err("unparseable Rust source mentions an external `mod` declaration".into());
        }
        return Ok(Vec::new());
    };
    let empty = BTreeSet::new();
    let file_cfg_test = matches!(
        super::attrs::classify_attrs(&file.attrs, &empty, &empty),
        Ok(super::attrs::ItemClass::TestOnly { .. })
    );
    struct ModFinder {
        scope: Vec<String>,
        ancestor_path_dirs: Vec<Vec<String>>,
        in_cfg_test: bool,
        out: Vec<super::ExternalModChange>,
        unresolved_path: bool,
    }
    impl<'ast> Visit<'ast> for ModFinder {
        fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
            let name = unraw(&m.ident);
            let (path_attrs, unresolved) = mod_path_attrs(&m.attrs);
            if unresolved {
                self.unresolved_path = true;
            }
            let empty = BTreeSet::new();
            let this_test_only = self.in_cfg_test
                || matches!(
                    super::attrs::classify_attrs(&m.attrs, &empty, &empty),
                    Ok(super::attrs::ItemClass::TestOnly { .. })
                );
            if m.content.is_some() {
                let mut seg_opts = vec![name.clone()];
                for p in path_attrs {
                    if !seg_opts.contains(&p) {
                        seg_opts.push(p);
                    }
                }
                let prev_test = self.in_cfg_test;
                self.in_cfg_test = this_test_only;
                self.scope.push(name);
                self.ancestor_path_dirs.push(seg_opts);
                visit::visit_item_mod(self, m);
                self.ancestor_path_dirs.pop();
                self.scope.pop();
                self.in_cfg_test = prev_test;
            } else {
                self.out.push(super::ExternalModChange {
                    scope: self.scope.clone(),
                    ancestor_path_dirs: self.ancestor_path_dirs.clone(),
                    name,
                    effective_cfg: enclosing_cfg_signature(&m.attrs),
                    path_attrs,
                    has_unresolved_path: unresolved,
                    is_test_only: this_test_only,
                    is_pure_repath: false,
                    was_path_attrs: None,
                });
            }
        }
        fn visit_item(&mut self, item: &'ast syn::Item) {
            if let syn::Item::Verbatim(tokens) = item {
                if tokens_declare_external_mod(tokens) {
                    self.unresolved_path = true;
                }
            } else {
                visit::visit_item(self, item);
            }
        }
    }
    let mut finder = ModFinder {
        scope: Vec::new(),
        ancestor_path_dirs: Vec::new(),
        in_cfg_test: file_cfg_test,
        out: Vec::new(),
        unresolved_path: false,
    };
    finder.visit_file(&file);
    if finder.unresolved_path {
        return Err("external `mod` carries an unresolvable non-literal `#[path = ...]`".into());
    }
    Ok(finder.out)
}

/// Compute candidate raw paths (preserving `..` segments so `TreeIndex::resolve`
/// expands tracked symlinks BEFORE collapsing `..`, matching POSIX semantics)
/// that an external `mod name;` declaration inside `decl_file` can resolve to
/// under Rust's module path rules.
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

    let join_raw = |prefix: &str, sub: &str| -> Result<String, String> {
        if sub.starts_with('/') {
            return Err(format!(
                "{decl_file}: changed `mod {};` has absolute `#[path = \"{sub}\"]` outside repository root",
                ext.name
            ));
        }
        Ok(if prefix.is_empty() {
            sub.to_owned()
        } else {
            format!("{prefix}/{sub}")
        })
    };

    // Even `mod.rs` can be a non-directory submodule via `mod r#mod;` (whose
    // children live under `<base_dir>/mod/...`), just as `lib.rs` and `main.rs`
    // can be nested submodules. Conservatively check both `<stem>/` and
    // `base_dir` for every file.
    let mut start_dirs = Vec::new();
    start_dirs.push(join_raw(&base_dir, stem)?);
    if !start_dirs.contains(&base_dir) {
        start_dirs.push(base_dir.clone());
    }

    let mut dirs = start_dirs;
    for seg_options in &ext.ancestor_path_dirs {
        let mut next = Vec::new();
        for cur in &dirs {
            for seg in seg_options {
                let p = join_raw(cur, seg)?;
                if !next.contains(&p) {
                    next.push(p);
                }
            }
        }
        for seg in seg_options {
            let p = join_raw(&base_dir, seg)?;
            if !next.contains(&p) {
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
            for d in &dirs {
                let p = join_raw(d, custom)?;
                if !out.contains(&p) {
                    out.push(p);
                }
            }
            let p = join_raw(&base_dir, custom)?;
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    for d in &dirs {
        for cand in [format!("{}.rs", ext.name), format!("{}/mod.rs", ext.name)] {
            let p = join_raw(d, &cand)?;
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    Ok(out)
}
