//! Rust attribute and token classification for inline negative planning.
//!
//! Uses `syn` AST parsing and 3-valued Kleene logic (`True`, `False`, `Unknown`)
//! over `#[cfg(...)]` / `#[cfg_attr(...)]` predicates (including Rust boolean
//! literals `true`/`false` and trailing commas) so:
//! - Only items provably absent in all non-test builds are stripped as test-only.
//! - Conditional test attributes like `#[cfg_attr(windows, test)]` or
//!   `#[cfg_attr(test, test)]` are NEVER stripped from production and fail closed
//!   when edited or conditionally activated.
//! - Transitive aliases (`use core::prelude::v1::test as a; use a as b;`),
//!   locally shadowed tool namespaces (`mod clippy { ... }`), non-test macros
//!   generating `#[test]` / `#[$meta]`, and cross-file re-exports/macros fail
//!   closed.

use std::collections::BTreeSet;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};

use super::tokens::{
    collect_tt_metavars, is_dynamic_macro_bang, tokens_contain_pound,
    tokens_have_unresolved_include_ref,
};
use syn::{Attribute, Ident, LitBool, Meta, MetaList, Path, Token, UseTree};

/// Classification of a Rust item with respect to test vs. production builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ItemClass {
    /// Compiled in non-test builds (production code).
    Production,
    /// Provably absent in all non-test builds (`#[cfg(test)]`, `#[test]`,
    /// `#[tokio::test]`, `#[cfg_attr(all(), test)]`, `#[cfg_attr(true, test)]`).
    TestOnly {
        /// True when the item itself carries a test entry-point attribute.
        is_test_entry: bool,
    },
    /// Compiles in production under at least some configurations AND may act as
    /// a test under `--test`, or uses an ambiguous qualified test attribute.
    /// Never stripped from production; refuses if added, modified, or activated.
    AmbiguousMixed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tri {
    True,
    False,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AttrEffect {
    None,
    CfgTestOnly,
    UnconditionalTestEntry,
    AmbiguousMixed(String),
}

/// Rust `cfg(...)` predicate expression supporting `true`, `false`, bare
/// identifiers (`test`, `unix`), `key = value`, and `all`/`any`/`not` with
/// optional trailing commas.
enum CfgExpr {
    Bool(bool),
    Ident(String),
    Other,
    List {
        name: String,
        args: Vec<CfgExpr>,
        raw_tokens: TokenStream,
    },
}

impl Parse for CfgExpr {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        if input.peek(LitBool) {
            let b: LitBool = input.parse()?;
            return Ok(Self::Bool(b.value));
        }
        let path: Path = input.parse()?;
        if input.peek(syn::token::Paren) {
            let content;
            syn::parenthesized!(content in input);
            let raw_tokens: TokenStream = content.fork().parse()?;
            let name = path_last_segment(&path);
            if matches!(name.as_str(), "all" | "any" | "not") {
                let args: Punctuated<CfgExpr, Token![,]> =
                    content.parse_terminated(CfgExpr::parse, Token![,])?;
                Ok(Self::List {
                    name,
                    args: args.into_iter().collect(),
                    raw_tokens,
                })
            } else {
                let _: TokenStream = content.parse()?;
                Ok(Self::List {
                    name,
                    args: Vec::new(),
                    raw_tokens,
                })
            }
        } else if input.peek(Token![=]) {
            let _: Token![=] = input.parse()?;
            let _: syn::Expr = input.parse()?;
            Ok(Self::Other)
        } else if let Some(ident) = path.get_ident() {
            Ok(Self::Ident(unraw(ident)))
        } else {
            Ok(Self::Other)
        }
    }
}

struct SingleCfgArg(CfgExpr);

impl Parse for SingleCfgArg {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let expr: CfgExpr = input.parse()?;
        let _ = input.parse::<Option<Token![,]>>()?;
        if !input.is_empty() {
            return Err(input.error("expected a single cfg predicate"));
        }
        Ok(Self(expr))
    }
}

struct CfgAttrArgs {
    pred: CfgExpr,
    applied: Vec<Meta>,
}

impl Parse for CfgAttrArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let pred: CfgExpr = input.parse()?;
        let mut applied = Vec::new();
        while input.peek(Token![,]) {
            let _: Token![,] = input.parse()?;
            if input.is_empty() {
                break;
            }
            applied.push(input.parse()?);
        }
        if !input.is_empty() {
            return Err(input.error("unexpected token in cfg_attr"));
        }
        Ok(Self { pred, applied })
    }
}

/// Canonical identifier name with any `r#` raw-identifier prefix removed
/// and the sole Unicode-NFC-to-ASCII identifier character (`U+212A` KELVIN
/// SIGN `K` -> `K`) normalized so `#[attrs::K]` and `mod K;` match `K`
/// identically to `rustc` under RFC 2457 NFC normalization.
pub(super) fn unraw(ident: &Ident) -> String {
    let s = ident.to_string();
    let raw = s.strip_prefix("r#").unwrap_or(&s);
    if raw.contains('\u{212A}') {
        raw.replace('\u{212A}', "K")
    } else {
        raw.to_owned()
    }
}

/// NFC-safe set membership: exact match for ASCII identifiers, and fail-closed
/// match whenever BOTH `name` and at least one entry in `aliases` are non-ASCII
/// (since rustc normalizes Unicode identifiers to NFC, e.g. `café` == `cafe\u{301}`).
pub(super) fn matches_alias(name: &str, aliases: &BTreeSet<String>) -> bool {
    aliases.contains(name) || (!name.is_ascii() && aliases.iter().any(|a| !a.is_ascii()))
}

pub(super) fn is_test_attr_name(name: &str) -> bool {
    matches!(
        name,
        "test" | "wasm_bindgen_test" | "rstest" | "test_case" | "quickcheck" | "proptest"
    )
}

/// Collect all identifiers transitively bound via `use ...::<test|cfg|...> as
/// <alias>` (including chains and aliases targeting names already in the seed
/// set such as `use core::prelude::v1::test as quickcheck;`), all locally
/// declared/imported namespace names (`mod clippy`, `use ... as clippy`, etc.),
/// and whether the file contains any glob `use ...::*;`.
pub(super) fn collect_file_bindings(
    file: &syn::File,
    aliases: &mut BTreeSet<String>,
    local_namespaces: &mut BTreeSet<String>,
) -> bool {
    struct BindingCollector {
        renames: Vec<(String, String)>,
        namespaces: BTreeSet<String>,
        has_glob_use: bool,
    }
    impl<'ast> Visit<'ast> for BindingCollector {
        fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
            self.namespaces.insert(unraw(&m.ident));
            visit::visit_item_mod(self, m);
        }
        fn visit_item_extern_crate(&mut self, ec: &'ast syn::ItemExternCrate) {
            let name = ec
                .rename
                .as_ref()
                .map(|(_, id)| unraw(id))
                .unwrap_or_else(|| unraw(&ec.ident));
            self.namespaces.insert(name);
            visit::visit_item_extern_crate(self, ec);
        }
        fn visit_item_use(&mut self, u: &'ast syn::ItemUse) {
            let mut prefix = Vec::new();
            self.walk_use_tree(&mut prefix, &u.tree);
        }
        fn visit_item(&mut self, item: &'ast syn::Item) {
            if let syn::Item::Verbatim(tokens) = item {
                let mut unused_wildcards = BTreeSet::new();
                let mut has_dynamic = false;
                let mut mentions_kw = false;
                let mut unused_as = false;
                let mut raw_renames = Vec::new();
                let mut shadowed = BTreeSet::new();
                super::tokens::scan_use_tokens(
                    tokens,
                    false,
                    false,
                    false,
                    false,
                    &mut raw_renames,
                    &mut unused_wildcards,
                    &mut has_dynamic,
                    &mut mentions_kw,
                    &mut unused_as,
                    &mut shadowed,
                );
                for (orig, alias) in raw_renames {
                    self.namespaces.insert(alias.clone());
                    self.renames.push((orig, alias));
                }
                self.namespaces.extend(shadowed);
                if has_dynamic
                    || (super::tokens::tokens_contain_keyword(tokens, "use")
                        && super::tokens::tokens_contain_star(tokens))
                {
                    self.has_glob_use = true;
                }
                if mentions_kw {
                    super::tokens::collect_verbatim_bound_idents(tokens, &mut self.namespaces);
                }
            } else {
                visit::visit_item(self, item);
            }
        }
    }
    impl BindingCollector {
        fn walk_use_tree(&mut self, prefix: &mut Vec<String>, tree: &UseTree) {
            match tree {
                UseTree::Path(p) => {
                    prefix.push(unraw(&p.ident));
                    self.walk_use_tree(prefix, &p.tree);
                    prefix.pop();
                }
                UseTree::Group(g) => {
                    for item in &g.items {
                        self.walk_use_tree(prefix, item);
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
                        self.renames.push((resolved_orig, alias.clone()));
                        self.namespaces.insert(alias);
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
                        self.namespaces.insert(bound);
                    }
                }
                UseTree::Glob(_) => {
                    self.has_glob_use = true;
                }
            }
        }
    }

    let mut collector = BindingCollector {
        renames: Vec::new(),
        namespaces: BTreeSet::new(),
        has_glob_use: false,
    };
    collector.visit_file(file);
    local_namespaces.extend(collector.namespaces);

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

    loop {
        let mut changed = false;
        for (orig, alias) in &collector.renames {
            if matches_alias(orig, &tainted) {
                if aliases.insert(alias.clone()) {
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
    collector.has_glob_use
}

/// Evaluate a `CfgExpr` under 3-valued Kleene logic where `test` is fixed to
/// `test_val` and all other non-boolean predicates are `Unknown`.
fn eval_cfg(expr: &CfgExpr, test_val: bool) -> Result<Tri, String> {
    match expr {
        CfgExpr::Bool(true) => Ok(Tri::True),
        CfgExpr::Bool(false) => Ok(Tri::False),
        CfgExpr::Ident(name) => {
            if name == "test" {
                Ok(if test_val { Tri::True } else { Tri::False })
            } else {
                Ok(Tri::Unknown)
            }
        }
        CfgExpr::Other => Ok(Tri::Unknown),
        CfgExpr::List {
            name,
            args,
            raw_tokens,
        } => match name.as_str() {
            "all" => {
                let mut acc = Tri::True;
                for arg in args {
                    match eval_cfg(arg, test_val)? {
                        Tri::False => return Ok(Tri::False),
                        Tri::Unknown => acc = Tri::Unknown,
                        Tri::True => {}
                    }
                }
                Ok(acc)
            }
            "any" => {
                let mut acc = Tri::False;
                for arg in args {
                    match eval_cfg(arg, test_val)? {
                        Tri::True => return Ok(Tri::True),
                        Tri::Unknown => acc = Tri::Unknown,
                        Tri::False => {}
                    }
                }
                Ok(acc)
            }
            "not" => {
                if args.len() != 1 {
                    return Err("expected a single predicate inside cfg(not(...))".into());
                }
                Ok(match eval_cfg(&args[0], test_val)? {
                    Tri::True => Tri::False,
                    Tri::False => Tri::True,
                    Tri::Unknown => Tri::Unknown,
                })
            }
            _ => {
                if tokens_mention_ident(raw_tokens, "test") {
                    Err(format!(
                        "unsupported cfg predicate `{name}(...)` mentioning `test`"
                    ))
                } else {
                    Ok(Tri::Unknown)
                }
            }
        },
    }
}

fn parse_cfg_list(list: &MetaList, ctx: &str) -> Result<CfgExpr, String> {
    list.parse_args::<SingleCfgArg>()
        .map(|s| s.0)
        .map_err(|e| format!("cannot parse {ctx}: {e}"))
}

pub(super) fn path_last_segment(path: &Path) -> String {
    path.segments
        .last()
        .map(|s| unraw(&s.ident))
        .unwrap_or_default()
}

pub(super) fn is_single_ident(path: &Path, expected: &str) -> bool {
    path.leading_colon.is_none()
        && path.segments.len() == 1
        && unraw(&path.segments[0].ident) == expected
}

fn classify_meta(
    meta: &Meta,
    aliases: &BTreeSet<String>,
    local_namespaces: &BTreeSet<String>,
) -> Result<AttrEffect, String> {
    let path = meta.path();
    let last = path_last_segment(path);
    if matches_alias(&last, aliases) {
        return Err(format!(
            "aliased test/cfg attribute `#[{last}]` is not supported for inline negative planning; use standard `#[test]`/`#[cfg(test)]` or a dedicated test file"
        ));
    }

    if is_single_ident(path, "cfg")
        && let Meta::List(list) = meta
    {
        let pred = parse_cfg_list(list, "#[cfg(...)]")?;
        let in_prod = eval_cfg(&pred, false)?;
        let in_test = eval_cfg(&pred, true)?;
        if in_prod == Tri::False && in_test != Tri::False {
            return Ok(AttrEffect::CfgTestOnly);
        }
        return Ok(AttrEffect::None);
    }

    if is_single_ident(path, "cfg_attr")
        && let Meta::List(list) = meta
    {
        let parsed: CfgAttrArgs = list
            .parse_args()
            .map_err(|e| format!("cannot parse #[cfg_attr(...)]: {e}"))?;
        let p_prod = eval_cfg(&parsed.pred, false)?;
        let p_test = eval_cfg(&parsed.pred, true)?;

        let mut effect = AttrEffect::None;
        for applied in &parsed.applied {
            if is_single_ident(applied.path(), "cfg")
                && let Meta::List(inner_cfg) = applied
            {
                let q = parse_cfg_list(inner_cfg, "nested cfg inside cfg_attr")?;
                let q_prod = eval_cfg(&q, false)?;
                let q_test = eval_cfg(&q, true)?;
                if p_prod == Tri::True && q_prod == Tri::False && q_test != Tri::False {
                    effect = AttrEffect::CfgTestOnly;
                }
                continue;
            }
            match classify_meta(applied, aliases, local_namespaces)? {
                AttrEffect::None => {}
                AttrEffect::CfgTestOnly => {
                    if p_prod == Tri::True && p_test == Tri::True {
                        effect = AttrEffect::CfgTestOnly;
                    }
                }
                AttrEffect::UnconditionalTestEntry => {
                    if p_prod == Tri::True && p_test == Tri::True {
                        return Ok(AttrEffect::UnconditionalTestEntry);
                    } else if p_prod == Tri::False && p_test == Tri::False {
                        // Predicate is never true in any build (e.g. `false` or `not(all())`).
                    } else {
                        effect = AttrEffect::AmbiguousMixed(format!(
                            "conditional test attribute `#[cfg_attr({}, ...)]` mixes production and test semantics; separate tests from production code",
                            list.tokens
                        ));
                    }
                }
                AttrEffect::AmbiguousMixed(why) => {
                    if !(p_prod == Tri::False && p_test == Tri::False) {
                        effect = AttrEffect::AmbiguousMixed(why);
                    }
                }
            }
        }
        return Ok(effect);
    }

    Ok(classify_test_path(path, local_namespaces))
}

/// Classify a non-`cfg`/`cfg_attr` attribute path by exact identity.
///
/// Known inert tool prefixes (`clippy::*`, `rustfmt::*`, `rust_analyzer::*`,
/// `diagnostic::*`) are treated as inert ONLY when no local module or `use`
/// shadows that namespace in the file.
fn classify_test_path(path: &Path, local_namespaces: &BTreeSet<String>) -> AttrEffect {
    let segs: Vec<String> = path.segments.iter().map(|s| unraw(&s.ident)).collect();
    let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    if path.leading_colon.is_none()
        && refs.len() >= 2
        && matches!(
            refs[0],
            "clippy" | "rustfmt" | "rust_analyzer" | "diagnostic"
        )
        && !local_namespaces.contains(refs[0])
    {
        return AttrEffect::None;
    }
    let builtin_test = match refs.as_slice() {
        ["test"] => path.leading_colon.is_none() && !local_namespaces.contains("test"),
        [
            "core" | "std",
            "prelude",
            "v1" | "rust_2015" | "rust_2018" | "rust_2021" | "rust_2024",
            "test",
        ] => !local_namespaces.contains(refs[0]),
        _ => false,
    };
    if builtin_test {
        return AttrEffect::UnconditionalTestEntry;
    }
    if refs.last().is_some_and(|last| is_test_attr_name(last)) {
        return AttrEffect::AmbiguousMixed(format!(
            "test-like or shadowed attribute `#[{}]` cannot be safely classified as test-only; use built-in `#[test]` or a dedicated test file",
            segs.join("::")
        ));
    }
    AttrEffect::None
}

/// Classify a Rust item's outer attributes.
pub(super) fn classify_attrs(
    attrs: &[Attribute],
    aliases: &BTreeSet<String>,
    local_namespaces: &BTreeSet<String>,
) -> Result<ItemClass, String> {
    let mut has_cfg_test = false;
    let mut has_unconditional_test = false;
    let mut ambiguous: Option<String> = None;

    for attr in attrs {
        match classify_meta(&attr.meta, aliases, local_namespaces)? {
            AttrEffect::None => {}
            AttrEffect::CfgTestOnly => has_cfg_test = true,
            AttrEffect::UnconditionalTestEntry => has_unconditional_test = true,
            AttrEffect::AmbiguousMixed(why) => {
                if ambiguous.is_none() {
                    ambiguous = Some(why);
                }
            }
        }
    }

    if has_cfg_test || has_unconditional_test {
        let mut extra = BTreeSet::new();
        for attr in attrs {
            collect_non_test_attrs(&attr.meta, aliases, local_namespaces, &mut extra)?;
        }
        if let Some(first) = extra.into_iter().next() {
            return Ok(ItemClass::AmbiguousMixed(format!(
                "item mixes `#[test]`/`#[cfg(test)]` with non-builtin attribute `#[{first}]` that can strip or rewrite test semantics; separate tests from production code"
            )));
        }
    }

    if has_cfg_test {
        Ok(ItemClass::TestOnly {
            is_test_entry: has_unconditional_test || ambiguous.is_some(),
        })
    } else if has_unconditional_test {
        Ok(ItemClass::TestOnly {
            is_test_entry: true,
        })
    } else if let Some(why) = ambiguous {
        Ok(ItemClass::AmbiguousMixed(why))
    } else {
        Ok(ItemClass::Production)
    }
}

fn collect_non_test_attrs(
    meta: &Meta,
    aliases: &BTreeSet<String>,
    local_namespaces: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) -> Result<(), String> {
    if is_single_ident(meta.path(), "cfg_attr")
        && let Meta::List(list) = meta
        && let Ok(parsed) = list.parse_args::<CfgAttrArgs>()
    {
        for applied in &parsed.applied {
            collect_non_test_attrs(applied, aliases, local_namespaces, out)?;
        }
        return Ok(());
    }
    if matches!(
        classify_meta(meta, aliases, local_namespaces)?,
        AttrEffect::CfgTestOnly | AttrEffect::UnconditionalTestEntry
    ) {
        return Ok(());
    }
    let path = meta.path();
    let is_builtin_test_helper = path.leading_colon.is_none() && path.segments.len() == 1 && {
        let name = unraw(&path.segments[0].ident);
        matches!(name.as_str(), "ignore" | "should_panic") && !local_namespaces.contains(&name)
    };
    if is_builtin_test_helper {
        return Ok(());
    }
    collect_unknown_meta_names(meta, local_namespaces, false, out);
    Ok(())
}

/// Record any unrecognized attribute names on an item (including applied
/// attributes nested inside `#[cfg_attr(pred, ...)]`) so `ci.rs` can verify
/// whether any `.rs` file in `head` transitively re-exports `test` under that
/// name.
///
/// Builtin/inert prefixes (`clippy`, `rustfmt`, `rust_analyzer`, `diagnostic`,
/// `tokio`, `serde`, `clap`, etc.) are ONLY exempted when NOT shadowed by a
/// locally declared module or import (`local_namespaces`).
pub(super) fn collect_unknown_attr_names(
    attrs: &[Attribute],
    local_namespaces: &BTreeSet<String>,
    has_glob_use: bool,
    out: &mut BTreeSet<String>,
) {
    for attr in attrs {
        collect_unknown_meta_names(&attr.meta, local_namespaces, has_glob_use, out);
    }
}

pub(super) fn collect_unknown_meta_names(
    meta: &Meta,
    local_namespaces: &BTreeSet<String>,
    has_glob_use: bool,
    out: &mut BTreeSet<String>,
) {
    let path = meta.path();
    if is_single_ident(path, "cfg_attr")
        && let Meta::List(list) = meta
        && let Ok(parsed) = list.parse_args::<CfgAttrArgs>()
    {
        for applied in &parsed.applied {
            collect_unknown_meta_names(applied, local_namespaces, has_glob_use, out);
        }
        return;
    }

    if path.leading_colon.is_none()
        && is_single_ident(path, "derive")
        && !has_glob_use
        && !local_namespaces.contains("derive")
        && let Meta::List(list) = meta
    {
        let Ok(traits) = list
            .parse_args_with(syn::punctuated::Punctuated::<Path, syn::Token![,]>::parse_terminated)
        else {
            out.insert("derive".to_owned());
            return;
        };
        for trait_path in &traits {
            let t_segs: Vec<String> = trait_path
                .segments
                .iter()
                .map(|s| unraw(&s.ident))
                .collect();
            let Some(t_last) = t_segs.last().map(String::as_str) else {
                continue;
            };
            let builtin_derive = trait_path.leading_colon.is_none()
                && t_segs.len() == 1
                && !has_glob_use
                && !local_namespaces.contains(t_last)
                && super::util::BUILTIN_DERIVES.contains(&t_last);
            if !builtin_derive {
                out.insert(t_last.to_owned());
            }
        }
        return;
    }

    let segs: Vec<String> = path.segments.iter().map(|s| unraw(&s.ident)).collect();
    let Some(first) = segs.first().map(String::as_str) else {
        return;
    };
    let Some(last) = segs.last().map(String::as_str) else {
        return;
    };
    let builtin_single = path.leading_colon.is_none()
        && segs.len() == 1
        && !has_glob_use
        && !local_namespaces.contains(first)
        && super::util::BUILTIN_SINGLE_ATTRS.contains(&first);
    // Only exempt genuine built-in rustc inert tool namespaces, and only when
    // the file neither shadows that namespace nor imports via a glob `use *`.
    let unshadowed_tool = path.leading_colon.is_none()
        && segs.len() >= 2
        && !has_glob_use
        && !local_namespaces.contains(first)
        && super::tokens::TOOL_NAMESPACES.contains(&first);
    if builtin_single || unshadowed_tool {
        return;
    }
    out.insert(last.to_owned());
}

/// Normalized signature of all `#[cfg(...)]` and `#[cfg_attr(...)]` attributes
/// on a module, item, or file.
pub(super) fn enclosing_cfg_signature(attrs: &[Attribute]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for attr in attrs {
        if let Meta::List(list) = &attr.meta {
            let name = path_last_segment(&list.path);
            if matches!(name.as_str(), "cfg" | "cfg_attr") {
                out.push((name, list.tokens.to_string()));
            }
        }
    }
    out
}

/// Return true if a non-test `macro_rules!` body contains `#[test]`,
/// `#[cfg(test)]`, an aliased test/cfg attribute, OR an inner macro invocation
/// passing `test` or a test alias (e.g. `() => { make!(test); }`).
pub(super) fn macro_def_may_emit_test_attr(
    tokens: &TokenStream,
    aliases: &BTreeSet<String>,
) -> bool {
    let empty = BTreeSet::new();
    if tokens_have_unresolved_include_ref(tokens, aliases, &empty)
        || super::doc::macro_tokens_may_emit_doctest(tokens)
    {
        return true;
    }
    let mut tt_vars = BTreeSet::new();
    collect_tt_metavars(tokens, &mut tt_vars);
    let can_supply_hash = !tt_vars.is_empty() || tokens_contain_pound(tokens);
    macro_def_may_emit_test_attr_inner(tokens, aliases, can_supply_hash)
}

fn macro_def_may_emit_test_attr_inner(
    tokens: &TokenStream,
    aliases: &BTreeSet<String>,
    can_supply_hash: bool,
) -> bool {
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        // Catch `#[test]`, `#![test]`, `$hash [test]`, `$($h)* [test]`, AND
        // repetition-separated `$h $([test] fn $n() {})*`: whenever the macro
        // contains `#` or a `:tt` metavariable capable of supplying `#`, any
        // bracket group mentioning `test` or a test alias can form an attribute.
        if can_supply_hash
            && let TokenTree::Group(g) = &tts[i]
            && g.delimiter() == Delimiter::Bracket
            && bracket_tokens_may_be_test(&g.stream(), aliases)
        {
            return true;
        }
        // Catch metavariable macro dispatch (`$m!(...)`, `$m!$args`,
        // `$($p)...*!(...)`), which can forward `include!` or any test macro.
        if is_dynamic_macro_bang(&tts, i) {
            return true;
        }
        // Catch external `mod ...;` declarations (including `mod $m;` and
        // repetition `mod $($t)*;`) emitted by a macro.
        if let TokenTree::Ident(id) = &tts[i]
            && unraw(id) == "mod"
            && tokens_declare_external_mod(tokens)
        {
            return true;
        }
        // Catch indirect macro forwarding passing `test` as a meta argument
        // (e.g. `() => { make!(test); }`) OR invoking `include!(...)` /
        // `include!$args` (or an alias of `include!`).
        if let (TokenTree::Ident(id), Some(TokenTree::Punct(bang))) = (&tts[i], tts.get(i + 1))
            && bang.as_char() == '!'
        {
            let callee = unraw(id);
            let is_nested_macro_def =
                id == "macro_rules" && matches!(tts.get(i + 2), Some(TokenTree::Ident(_)));
            if !is_nested_macro_def {
                if callee == "include" || matches_alias(&callee, aliases) {
                    return true;
                }
                if let Some(TokenTree::Group(args)) = tts.get(i + 2)
                    && (macro_invocation_mentions_test(&args.stream(), aliases)
                        || tokens_mention_mod_keyword(&args.stream()))
                {
                    return true;
                }
            }
        }
        if let TokenTree::Group(g) = &tts[i]
            && macro_def_may_emit_test_attr_inner(&g.stream(), aliases, can_supply_hash)
        {
            return true;
        }
    }
    false
}

/// Return true if any item attribute is `#[macro_use]` directly OR nested
/// inside `#[cfg_attr(..., macro_use)]`.
pub(super) fn has_macro_use_attr(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .any(|a| meta_has_attr_ident(&a.meta, "macro_use"))
}

/// Return true if any item attribute is `#[macro_export]` directly OR nested
/// inside `#[cfg_attr(..., macro_export)]`.
pub(super) fn has_macro_export_attr(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .any(|a| meta_has_attr_ident(&a.meta, "macro_export"))
}

fn meta_has_attr_ident(meta: &Meta, target: &str) -> bool {
    if is_single_ident(meta.path(), target) {
        return true;
    }
    if is_single_ident(meta.path(), "cfg_attr")
        && let Meta::List(list) = meta
        && let Ok(parsed) = list.parse_args::<CfgAttrArgs>()
    {
        return parsed
            .applied
            .iter()
            .any(|m| meta_has_attr_ident(m, target));
    }
    false
}

/// Extract ALL `#[path = "..."]` string values on a module (including inside
/// `#[cfg_attr(..., path = "...")]`), plus a flag when any `#[path = ...]`
/// uses a non-literal expression (e.g. `concat!(...)`) that cannot be resolved
/// statically.
pub(super) fn mod_path_attrs(attrs: &[Attribute]) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let mut unresolved = false;
    for attr in attrs {
        collect_meta_paths(&attr.meta, &mut out, &mut unresolved);
    }
    (out, unresolved)
}

fn collect_meta_paths(meta: &Meta, out: &mut Vec<String>, unresolved: &mut bool) {
    if is_single_ident(meta.path(), "path") {
        if let Meta::NameValue(nv) = meta
            && let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(s),
                ..
            }) = &nv.value
        {
            out.push(s.value());
        } else {
            *unresolved = true;
        }
        return;
    }
    if is_single_ident(meta.path(), "cfg_attr")
        && let Meta::List(list) = meta
        && let Ok(parsed) = list.parse_args::<CfgAttrArgs>()
    {
        for applied in &parsed.applied {
            collect_meta_paths(applied, out, unresolved);
        }
    }
}

/// Return true if an arbitrary token stream contains a `mod` keyword that is
/// NOT unambiguously an inline module (`mod <ident> { ... }`). Catches direct
/// external modules (`mod cases;`, `mod $m;`, `mod $($t)*;`, `mod $($t)*`) AND
/// nested macro forwarding (`inner!(mod cases)`).
pub(super) fn tokens_declare_external_mod(tokens: &TokenStream) -> bool {
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if let TokenTree::Ident(id) = &tts[i]
            && unraw(id) == "mod"
        {
            let is_plain_inline = matches!(
                (tts.get(i + 1), tts.get(i + 2)),
                (Some(TokenTree::Ident(_)), Some(TokenTree::Group(g)))
                    if g.delimiter() == Delimiter::Brace
            );
            if !is_plain_inline {
                return true;
            }
        }
        if let TokenTree::Group(g) = &tts[i]
            && tokens_declare_external_mod(&g.stream())
        {
            return true;
        }
    }
    false
}

/// Return true if a macro invocation's input tokens contain the `mod` keyword
/// (e.g. `m!(mod cases)` or `items! { mod cases; }`).
pub(super) fn tokens_mention_mod_keyword(tokens: &TokenStream) -> bool {
    for tt in tokens.clone() {
        match tt {
            TokenTree::Ident(id) if unraw(&id) == "mod" => return true,
            TokenTree::Group(g) if tokens_mention_mod_keyword(&g.stream()) => return true,
            _ => {}
        }
    }
    false
}

/// Collect identifier names within an arbitrary macro invocation's token
/// stream (both inside `# [...]` attribute brackets AND top-level macro
/// arguments like `m!(crate::attrs::case)`) so cross-file test/cfg aliases
/// (including built-in-looking names like `#[crate::attrs::inline]`) still
/// reach `RepoScan`.
pub(super) fn collect_token_attr_names(tokens: &TokenStream, out: &mut BTreeSet<String>) {
    for tt in tokens.clone() {
        match tt {
            TokenTree::Ident(id) => {
                let name = unraw(&id);
                if !matches!(name.as_str(), "crate" | "super" | "self") {
                    out.insert(name);
                }
            }
            TokenTree::Group(g) => collect_token_attr_names(&g.stream(), out),
            _ => {}
        }
    }
}

/// Return true if a non-test item-level macro invocation (e.g. `make!(test)`
/// or `wrap!(include)`) passes `test`, `include`, or any test/include alias.
pub(super) fn macro_invocation_mentions_test(
    tokens: &TokenStream,
    aliases: &BTreeSet<String>,
) -> bool {
    for tt in tokens.clone() {
        match tt {
            TokenTree::Ident(id) => {
                let name = unraw(&id);
                if is_test_attr_name(&name) || name == "include" || matches_alias(&name, aliases) {
                    return true;
                }
            }
            TokenTree::Group(g) if macro_invocation_mentions_test(&g.stream(), aliases) => {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn bracket_tokens_may_be_test(tokens: &TokenStream, aliases: &BTreeSet<String>) -> bool {
    for tt in tokens.clone() {
        match tt {
            TokenTree::Ident(id) => {
                let name = unraw(&id);
                if is_test_attr_name(&name) || matches_alias(&name, aliases) {
                    return true;
                }
            }
            TokenTree::Group(g) if bracket_tokens_may_be_test(&g.stream(), aliases) => {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn tokens_mention_ident(tokens: &TokenStream, target: &str) -> bool {
    for tt in tokens.clone() {
        match tt {
            TokenTree::Ident(id) if unraw(&id) == target => return true,
            TokenTree::Group(g) if tokens_mention_ident(&g.stream(), target) => return true,
            _ => {}
        }
    }
    false
}
