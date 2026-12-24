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
use syn::{Attribute, Ident, Item, LitBool, Meta, MetaList, Path, Token, UseTree};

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

/// Canonical identifier name with any `r#` raw-identifier prefix removed.
pub(super) fn unraw(ident: &Ident) -> String {
    let s = ident.to_string();
    s.strip_prefix("r#").unwrap_or(&s).to_owned()
}

fn is_test_attr_name(name: &str) -> bool {
    matches!(
        name,
        "test" | "wasm_bindgen_test" | "rstest" | "test_case" | "quickcheck" | "proptest"
    )
}

/// Collect all identifiers transitively bound via `use ...::<test|cfg|...> as
/// <alias>` (including chains and aliases targeting names already in the seed
/// set such as `use core::prelude::v1::test as quickcheck;`) AND all locally
/// declared/imported namespace names (`mod clippy`, `use ... as clippy`, etc.).
pub(super) fn collect_file_bindings(
    file: &syn::File,
    aliases: &mut BTreeSet<String>,
    local_namespaces: &mut BTreeSet<String>,
) {
    struct BindingCollector {
        renames: Vec<(String, String)>,
        namespaces: BTreeSet<String>,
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
        fn visit_use_tree(&mut self, tree: &'ast UseTree) {
            match tree {
                UseTree::Rename(r) => {
                    let orig = unraw(&r.ident);
                    let alias = unraw(&r.rename);
                    if alias != "_" {
                        self.renames.push((orig, alias.clone()));
                        self.namespaces.insert(alias);
                    }
                }
                UseTree::Name(n) => {
                    self.namespaces.insert(unraw(&n.ident));
                }
                _ => {}
            }
            visit::visit_use_tree(self, tree);
        }
    }

    let mut collector = BindingCollector {
        renames: Vec::new(),
        namespaces: BTreeSet::new(),
    };
    collector.visit_file(file);
    local_namespaces.extend(collector.namespaces);

    let mut tainted: BTreeSet<String> = [
        "test",
        "cfg",
        "cfg_attr",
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
            if tainted.contains(orig) {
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

fn is_single_ident(path: &Path, expected: &str) -> bool {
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
    if aliases.contains(&last) {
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
    if refs.len() >= 2
        && matches!(
            refs[0],
            "clippy" | "rustfmt" | "rust_analyzer" | "diagnostic"
        )
        && !local_namespaces.contains(refs[0])
    {
        return AttrEffect::None;
    }
    let known = matches!(
        refs.as_slice(),
        ["test"]
            | ["rstest"]
            | ["rstest", "rstest"]
            | ["wasm_bindgen_test"]
            | ["wasm_bindgen_test", "wasm_bindgen_test"]
            | ["test_case"]
            | ["test_case", "test_case"]
            | ["quickcheck"]
            | ["quickcheck", "quickcheck"]
            | ["proptest"]
            | ["proptest", "proptest"]
            | [
                "core" | "std",
                "prelude",
                "v1" | "rust_2015" | "rust_2018" | "rust_2021" | "rust_2024",
                "test",
            ]
            | [
                "tokio" | "async_std" | "actix_rt" | "sqlx" | "test_log",
                "test",
            ]
    );
    if known {
        return AttrEffect::UnconditionalTestEntry;
    }
    if refs.len() >= 2 && refs.last().is_some_and(|last| is_test_attr_name(last)) {
        return AttrEffect::AmbiguousMixed(format!(
            "ambiguous qualified test attribute `#[{}]` cannot be safely classified; use standard `#[test]` or a dedicated test file",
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

/// Record any unrecognized attribute names on an item (including applied
/// attributes nested inside `#[cfg_attr(pred, ...)]`) so `ci.rs` can verify
/// whether any `.rs` file in `head` transitively re-exports `test` under that
/// name.
pub(super) fn collect_unknown_attr_names(attrs: &[Attribute], out: &mut BTreeSet<String>) {
    for attr in attrs {
        collect_unknown_meta_names(&attr.meta, out);
    }
}

fn collect_unknown_meta_names(meta: &Meta, out: &mut BTreeSet<String>) {
    let path = meta.path();
    if is_single_ident(path, "cfg_attr")
        && let Meta::List(list) = meta
        && let Ok(parsed) = list.parse_args::<CfgAttrArgs>()
    {
        for applied in &parsed.applied {
            collect_unknown_meta_names(applied, out);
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
    if matches!(
        first,
        "allow"
            | "warn"
            | "deny"
            | "forbid"
            | "expect"
            | "cfg"
            | "cfg_attr"
            | "doc"
            | "derive"
            | "inline"
            | "must_use"
            | "cold"
            | "deprecated"
            | "repr"
            | "no_mangle"
            | "export_name"
            | "link_section"
            | "track_caller"
            | "automatically_derived"
            | "non_exhaustive"
            | "macro_export"
            | "macro_use"
            | "path"
            | "serde"
            | "clap"
            | "arg"
            | "command"
            | "value"
            | "tokio"
            | "tracing"
            | "rustfmt"
            | "rust_analyzer"
            | "diagnostic"
    ) {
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
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    let mut i = 0;
    while i < tts.len() {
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
                && bracket_tokens_may_be_test(&g.stream(), aliases)
            {
                return true;
            }
        }
        // Catch indirect macro forwarding passing `test` as a meta argument,
        // e.g. `() => { make!(test); }`.
        if let (TokenTree::Ident(id), Some(TokenTree::Punct(bang)), Some(TokenTree::Group(args))) =
            (&tts[i], tts.get(i + 1), tts.get(i + 2))
            && bang.as_char() == '!'
            && unraw(id) != "macro_rules"
            && macro_invocation_mentions_test(&args.stream(), aliases)
        {
            return true;
        }
        if let TokenTree::Group(g) = &tts[i]
            && macro_def_may_emit_test_attr(&g.stream(), aliases)
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Collect unqualified names of all `<ident>!(...)` macro invocations inside a
/// `macro_rules!` token stream (for transitive macro call-graph propagation).
pub(super) fn collect_macro_callees(tokens: &TokenStream, out: &mut BTreeSet<String>) {
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if let (TokenTree::Ident(id), Some(TokenTree::Punct(bang)), Some(TokenTree::Group(_))) =
            (&tts[i], tts.get(i + 1), tts.get(i + 2))
            && bang.as_char() == '!'
        {
            let name = unraw(id);
            if name != "macro_rules" {
                out.insert(name);
            }
        }
        if let TokenTree::Group(g) = &tts[i] {
            collect_macro_callees(&g.stream(), out);
        }
    }
}

/// Return true if any item attribute is `#[macro_use]`.
pub(super) fn has_macro_use_attr(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .any(|a| is_single_ident(a.meta.path(), "macro_use"))
}

/// Extract the string value of `#[path = "..."]` if present on a module.
pub(super) fn mod_path_attr(attrs: &[Attribute]) -> Option<String> {
    for attr in attrs {
        if is_single_ident(attr.meta.path(), "path")
            && let Meta::NameValue(nv) = &attr.meta
            && let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(s),
                ..
            }) = &nv.value
        {
            return Some(s.value());
        }
    }
    None
}

/// Return true if a non-test item-level macro invocation (e.g. `make!(test)`)
/// passes `test` or any test alias, or carries `# [... test ...]`.
pub(super) fn macro_invocation_mentions_test(
    tokens: &TokenStream,
    aliases: &BTreeSet<String>,
) -> bool {
    for tt in tokens.clone() {
        match tt {
            TokenTree::Ident(id) => {
                let name = unraw(&id);
                if is_test_attr_name(&name) || aliases.contains(&name) {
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

/// Repo-wide index of cross-file `use ... as ...` renames and `macro_rules!`
/// definitions collected from `.rs` files in `head`, used to resolve
/// transitive cross-file attribute aliases and indirect macro-forwarding chains
/// while respecting reachability and local macro shadowing.
#[derive(Default)]
pub(crate) struct RepoScan {
    renames: Vec<(String, String)>,
    macros: Vec<RepoMacroDef>,
    has_macro_use: bool,
    imported_idents: BTreeSet<String>,
}

struct RepoMacroDef {
    file: String,
    name: String,
    exported: bool,
    tokens: TokenStream,
    callees: BTreeSet<String>,
}

impl RepoScan {
    pub(crate) fn ingest_file(&mut self, rel_path: &str, src: &str) {
        let (_, _, clean) = super::split_leading_prefix(src);
        let Ok(file) = syn::parse_file(clean) else {
            return;
        };
        struct Collector<'a> {
            rel_path: &'a str,
            scan: &'a mut RepoScan,
        }
        impl<'ast> Visit<'ast> for Collector<'_> {
            fn visit_use_tree(&mut self, tree: &'ast UseTree) {
                match tree {
                    UseTree::Rename(r) => {
                        let orig = unraw(&r.ident);
                        let alias = unraw(&r.rename);
                        if alias != "_" {
                            self.scan.renames.push((orig, alias.clone()));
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
                visit::visit_item_mod(self, m);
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
                    let exported = m
                        .attrs
                        .iter()
                        .any(|a| is_single_ident(a.meta.path(), "macro_export"));
                    let mut callees = BTreeSet::new();
                    collect_macro_callees(&m.mac.tokens, &mut callees);
                    self.scan.macros.push(RepoMacroDef {
                        file: self.rel_path.to_owned(),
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
            scan: self,
        };
        collector.visit_file(&file);
    }

    /// Check `needed_attrs` against the transitive repo-wide alias closure and
    /// `needed_macros` against the transitive reachable macro call graph.
    pub(crate) fn check(
        &self,
        needed_macros: &BTreeSet<String>,
        needed_attrs: &BTreeSet<String>,
    ) -> Option<String> {
        // 1. Transitive cross-file alias closure from test/cfg seed names.
        let mut tainted: BTreeSet<String> = [
            "test",
            "cfg",
            "cfg_attr",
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
            for (orig, alias) in &self.renames {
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

        // 2. Transitive test-generating macro propagation (catches multi-hop
        //    forwarding `wrapper!() => inner!() => #[test]`), filtered to
        //    macros that are actually reachable across files.
        if !needed_macros.is_empty() {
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
            for (idx, m) in self.macros.iter().enumerate() {
                if !test_gen[idx] || !needed_macros.contains(&m.name) {
                    continue;
                }
                let reachable =
                    m.exported || self.has_macro_use || self.imported_idents.contains(&m.name);
                if reachable {
                    return Some(format!(
                        "{}: macro `{}!` can generate `#[test]` items",
                        m.file, m.name
                    ));
                }
            }
        }

        let _ = Item::Verbatim;
        None
    }
}

fn bracket_tokens_may_be_test(tokens: &TokenStream, aliases: &BTreeSet<String>) -> bool {
    for tt in tokens.clone() {
        match tt {
            TokenTree::Ident(id) => {
                let name = unraw(&id);
                if is_test_attr_name(&name) || aliases.contains(&name) {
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
