//! Rust attribute and token classification for inline negative planning.
//!
//! Uses `syn` AST parsing and 3-valued Kleene logic (`True`, `False`, `Unknown`)
//! over `#[cfg(...)]` / `#[cfg_attr(...)]` predicates so:
//! - Only items provably absent in all non-test builds are stripped as test-only.
//! - Conditional test attributes like `#[cfg_attr(windows, test)]` or
//!   `#[cfg_attr(test, test)]` (which compile in production when their predicate
//!   is false) are NEVER stripped from production and fail closed when edited.
//! - Aliased test/cfg attributes (`use core::prelude::v1::test as check; #[check]`)
//!   and non-test macros containing `#[test]` / `#[cfg(test)]` fail closed.

use std::collections::BTreeSet;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{Attribute, Ident, Meta, MetaList, Path, Token, UseTree};

/// Classification of a Rust item with respect to test vs. production builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ItemClass {
    /// Compiled in non-test builds (production code).
    Production,
    /// Provably absent in all non-test builds (`#[cfg(test)]`, `#[test]`,
    /// `#[*::test]`, `#[cfg_attr(all(), test)]`, etc.).
    TestOnly {
        /// True when the item itself carries a test entry-point attribute
        /// (`#[test]`, `#[*::test]`, etc.), rather than being a support item
        /// inside `#[cfg(test)]`.
        is_test_entry: bool,
    },
    /// Compiles in production under at least some configurations AND may act as
    /// a test under `--test` (e.g. `#[cfg_attr(windows, test)]`,
    /// `#[cfg_attr(test, test)]`). Never stripped from production; refuses if
    /// added or modified.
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
/// <alias>` (including chains like `use core::prelude::v1::test as first;
/// use first as second;`) anywhere in the file, including inside blocks.
pub(super) fn collect_suspicious_aliases(file: &syn::File, out: &mut BTreeSet<String>) {
    struct RenameCollector(Vec<(String, String)>);
    impl<'ast> Visit<'ast> for RenameCollector {
        fn visit_use_tree(&mut self, tree: &'ast UseTree) {
            if let UseTree::Rename(r) = tree {
                let orig = unraw(&r.ident);
                let alias = unraw(&r.rename);
                if alias != "_" {
                    self.0.push((orig, alias));
                }
            }
            visit::visit_use_tree(self, tree);
        }
    }

    let mut collector = RenameCollector(Vec::new());
    collector.visit_file(file);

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
        for (orig, alias) in &collector.0 {
            if tainted.contains(orig) && tainted.insert(alias.clone()) {
                out.insert(alias.clone());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

/// Parse a single `Meta` argument inside `cfg(...)` or `not(...)`, accepting
/// Rust's optional trailing comma (e.g. `#[cfg(test,)]`, `#[cfg(not(windows,))]`)
/// while rejecting zero or multiple predicates.
fn parse_single_meta(list: &MetaList, ctx: &str) -> Result<Meta, String> {
    let args = list
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .map_err(|e| format!("cannot parse {ctx}: {e}"))?;
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Err(format!("expected a predicate inside {ctx}"));
    };
    if iter.next().is_some() {
        return Err(format!("expected a single predicate inside {ctx}"));
    }
    Ok(first)
}

/// Evaluate a `cfg(...)` predicate under 3-valued Kleene logic where `test` is
/// fixed to `test_val` and all other predicates (OS, arch, features, etc.) are
/// `Unknown`.
fn eval_cfg(meta: &Meta, test_val: bool) -> Result<Tri, String> {
    match meta {
        Meta::Path(path) => {
            if let Some(ident) = path.get_ident()
                && unraw(ident) == "test"
            {
                return Ok(if test_val { Tri::True } else { Tri::False });
            }
            Ok(Tri::Unknown)
        }
        Meta::NameValue(_) => Ok(Tri::Unknown),
        Meta::List(list) => {
            let name = list
                .path
                .get_ident()
                .map(unraw)
                .unwrap_or_else(|| path_last_segment(&list.path));
            match name.as_str() {
                "all" => {
                    let args = list
                        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                        .map_err(|e| format!("cannot parse cfg(all(...)): {e}"))?;
                    let mut acc = Tri::True;
                    for arg in &args {
                        match eval_cfg(arg, test_val)? {
                            Tri::False => return Ok(Tri::False),
                            Tri::Unknown => acc = Tri::Unknown,
                            Tri::True => {}
                        }
                    }
                    Ok(acc)
                }
                "any" => {
                    let args = list
                        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                        .map_err(|e| format!("cannot parse cfg(any(...)): {e}"))?;
                    let mut acc = Tri::False;
                    for arg in &args {
                        match eval_cfg(arg, test_val)? {
                            Tri::True => return Ok(Tri::True),
                            Tri::Unknown => acc = Tri::Unknown,
                            Tri::False => {}
                        }
                    }
                    Ok(acc)
                }
                "not" => {
                    let arg = parse_single_meta(list, "cfg(not(...))")?;
                    Ok(match eval_cfg(&arg, test_val)? {
                        Tri::True => Tri::False,
                        Tri::False => Tri::True,
                        Tri::Unknown => Tri::Unknown,
                    })
                }
                _ => {
                    if tokens_mention_ident(&list.tokens, "test") {
                        Err(format!(
                            "unsupported cfg predicate `{name}(...)` mentioning `test`"
                        ))
                    } else {
                        Ok(Tri::Unknown)
                    }
                }
            }
        }
    }
}

fn path_last_segment(path: &Path) -> String {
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

fn classify_meta(meta: &Meta, aliases: &BTreeSet<String>) -> Result<AttrEffect, String> {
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
        let pred = parse_single_meta(list, "#[cfg(...)]")?;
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
        let args = list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .map_err(|e| format!("cannot parse #[cfg_attr(...)]: {e}"))?;
        let mut iter = args.iter();
        let Some(pred) = iter.next() else {
            return Ok(AttrEffect::None);
        };
        let p_prod = eval_cfg(pred, false)?;
        let p_test = eval_cfg(pred, true)?;

        let mut effect = AttrEffect::None;
        for applied in iter {
            if is_single_ident(applied.path(), "cfg")
                && let Meta::List(inner_cfg) = applied
            {
                let q = parse_single_meta(inner_cfg, "nested cfg inside cfg_attr")?;
                let q_prod = eval_cfg(&q, false)?;
                let q_test = eval_cfg(&q, true)?;
                if p_prod == Tri::True && q_prod == Tri::False && q_test != Tri::False {
                    effect = AttrEffect::CfgTestOnly;
                }
                continue;
            }
            match classify_meta(applied, aliases)? {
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
                        // Predicate is never true in any build (e.g. `not(all())`).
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

    Ok(classify_test_path(path))
}

/// Classify a non-`cfg`/`cfg_attr` attribute path by exact identity.
///
/// Known inert tool prefixes (`clippy::*`, `rustfmt::*`, `rust_analyzer::*`,
/// `diagnostic::*`) are always production attributes so `#[clippy::test]` can
/// never hide a production edit. Only established test attribute paths are
/// classified as `UnconditionalTestEntry`; any other qualified path ending in
/// a test attribute name (e.g. `#[p::test]`) fails closed as `AmbiguousMixed`.
fn classify_test_path(path: &Path) -> AttrEffect {
    let segs: Vec<String> = path.segments.iter().map(|s| unraw(&s.ident)).collect();
    let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    if refs.len() >= 2
        && matches!(
            refs[0],
            "clippy" | "rustfmt" | "rust_analyzer" | "diagnostic"
        )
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
            | ["quickcheck", "quickcheck"]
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
) -> Result<ItemClass, String> {
    let mut has_cfg_test = false;
    let mut has_unconditional_test = false;
    let mut ambiguous: Option<String> = None;

    for attr in attrs {
        match classify_meta(&attr.meta, aliases)? {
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

/// Normalized signature of all `#[cfg(...)]` and `#[cfg_attr(...)]` attributes
/// on a non-test enclosing module, used to detect conditional-compilation
/// changes between `base` and `head`.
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

/// Return true if a non-test `Item::Macro` token stream contains an attribute
/// invoking `#[test]`, `#[*::test]`, `#[cfg(...test...)]`, or any aliased
/// test/cfg identifier (catching macro-generated tests outside `#[cfg(test)]`).
pub(super) fn macro_tokens_contain_test_attr(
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
                && bracket_tokens_mention_test(&g.stream(), aliases)
            {
                return true;
            }
        }
        if let TokenTree::Group(g) = &tts[i]
            && macro_tokens_contain_test_attr(&g.stream(), aliases)
        {
            return true;
        }
        i += 1;
    }
    false
}

fn bracket_tokens_mention_test(tokens: &TokenStream, aliases: &BTreeSet<String>) -> bool {
    for tt in tokens.clone() {
        match tt {
            TokenTree::Ident(id) => {
                let name = unraw(&id);
                if is_test_attr_name(&name) || aliases.contains(&name) {
                    return true;
                }
            }
            TokenTree::Group(g) if bracket_tokens_mention_test(&g.stream(), aliases) => {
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
