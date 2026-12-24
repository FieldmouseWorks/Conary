//! Pure token-stream scanners for macro re-export, attribute-forwarding, and
//! test/activation detection used by `RepoScan`.

use std::collections::BTreeSet;

use super::attrs::{is_test_attr_name, matches_alias, tokens_declare_external_mod, unraw};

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
    let mut tt_vars = BTreeSet::new();
    collect_tt_metavars(tokens, &mut tt_vars);
    let has_pound = tokens_contain_pound(tokens);
    let has_dollar = tokens_contain_dollar(tokens);
    // Any macro combining `#` with a `$` metavariable (e.g. `#[$a]`, `# $attr`,
    // `helper!(#, $a)`) OR combining a `:tt` metavariable (capable of supplying
    // `#`) with a `[...]` bracket containing `$` (e.g. `$h [$a] fn added() {}`)
    // can construct an attribute from caller-supplied tokens.
    if has_pound && has_dollar {
        return true;
    }
    !tt_vars.is_empty() && tokens_contain_bracket_with_dollar(tokens)
}

fn tokens_contain_bracket_with_dollar(tokens: &proc_macro2::TokenStream) -> bool {
    use proc_macro2::{Delimiter, TokenTree};
    for tt in tokens.clone() {
        if let TokenTree::Group(g) = tt {
            if g.delimiter() == Delimiter::Bracket && tokens_contain_dollar(&g.stream()) {
                return true;
            }
            if tokens_contain_bracket_with_dollar(&g.stream()) {
                return true;
            }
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
/// `#[path = "..."]`, `#[crate::attrs::case]`, `mod cases;`, dangerous `use`,
/// `include!(...)`, or a nested invocation of a dangerous macro), without
/// matching ordinary identifier arguments like `getter!(path)` or benign
/// `use std::primitive::u8;`.
pub(super) fn tokens_may_contain_test_or_activation(
    tokens: &proc_macro2::TokenStream,
    derived_aliases: &BTreeSet<String>,
    test_names: &BTreeSet<String>,
) -> bool {
    use proc_macro2::{Delimiter, TokenTree};
    if tokens_declare_external_mod(tokens)
        || (tokens_contain_pound(tokens) && tokens_mention_bare_test_attr(tokens, derived_aliases))
    {
        return true;
    }
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    let mut in_use = false;
    for i in 0..tts.len() {
        match &tts[i] {
            TokenTree::Punct(p) if p.as_char() == ';' => {
                in_use = false;
            }
            TokenTree::Punct(p) if in_use && p.as_char() == '*' => {
                return true;
            }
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
                    in_use = true;
                    continue;
                }
                if in_use {
                    let name = unraw(id);
                    if id == "as"
                        || is_test_attr_name(&name)
                        || matches!(name.as_str(), "cfg" | "cfg_attr" | "include")
                        || matches_alias(&name, derived_aliases)
                        || matches_alias(&name, test_names)
                    {
                        return true;
                    }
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
            TokenTree::Group(g) => {
                if in_use && g.delimiter() == Delimiter::Brace {
                    if tokens_mention_use_activation(&g.stream(), derived_aliases, test_names) {
                        return true;
                    }
                } else if tokens_may_contain_test_or_activation(
                    &g.stream(),
                    derived_aliases,
                    test_names,
                ) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn tokens_mention_use_activation(
    tokens: &proc_macro2::TokenStream,
    derived_aliases: &BTreeSet<String>,
    test_names: &BTreeSet<String>,
) -> bool {
    use proc_macro2::TokenTree;
    for tt in tokens.clone() {
        match tt {
            TokenTree::Punct(p) if p.as_char() == '*' => return true,
            TokenTree::Ident(id) => {
                let name = unraw(&id);
                if id == "as"
                    || is_test_attr_name(&name)
                    || matches!(name.as_str(), "cfg" | "cfg_attr" | "include")
                    || matches_alias(&name, derived_aliases)
                    || matches_alias(&name, test_names)
                {
                    return true;
                }
            }
            TokenTree::Group(g)
                if tokens_mention_use_activation(&g.stream(), derived_aliases, test_names) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

pub(super) const TOOL_NAMESPACES: &[&str] = &["clippy", "rustfmt", "rust_analyzer", "diagnostic"];

#[allow(clippy::too_many_arguments)]
pub(super) fn scan_macro_def_reexports(
    tokens: &proc_macro2::TokenStream,
    renames: &mut Vec<(String, String)>,
    wildcard_aliases: &mut BTreeSet<String>,
    has_dynamic_alias: &mut bool,
    mentions_binding_kw: &mut bool,
    has_as_in_expansion: &mut bool,
    shadowed_tools: &mut BTreeSet<String>,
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
                false,
                renames,
                wildcard_aliases,
                has_dynamic_alias,
                mentions_binding_kw,
                has_as_in_expansion,
                shadowed_tools,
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
            false,
            renames,
            wildcard_aliases,
            has_dynamic_alias,
            mentions_binding_kw,
            has_as_in_expansion,
            shadowed_tools,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn scan_use_tokens(
    tokens: &proc_macro2::TokenStream,
    mut in_use: bool,
    in_use_brace: bool,
    is_macro_def: bool,
    suppress_bare_as: bool,
    renames: &mut Vec<(String, String)>,
    wildcard_aliases: &mut BTreeSet<String>,
    has_dynamic_alias: &mut bool,
    mentions_binding_kw: &mut bool,
    has_as_in_expansion: &mut bool,
    shadowed_tools: &mut BTreeSet<String>,
) {
    use proc_macro2::{Delimiter, TokenTree};
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    let mut use_saw_ident = in_use_brace;
    let mut in_extern_crate = false;
    let mut suppress_until_brace = false;
    let mut suppress_until_semi = false;
    for i in 0..tts.len() {
        match &tts[i] {
            TokenTree::Punct(p) => {
                if p.as_char() == ';' {
                    if in_use && !use_saw_ident {
                        *has_dynamic_alias = true;
                    }
                    in_use = false;
                    use_saw_ident = false;
                    in_extern_crate = false;
                    suppress_until_brace = false;
                    suppress_until_semi = false;
                } else if in_extern_crate && p.as_char() == '$' {
                    // Macro-synthesized `extern crate ... as $name;` can shadow
                    // any inert tool namespace crate-wide.
                    shadowed_tools.extend(TOOL_NAMESPACES.iter().map(|s| (*s).to_owned()));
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
                if id == "mod" {
                    match tts.get(i + 1) {
                        Some(TokenTree::Ident(n)) => {
                            let s = unraw(n);
                            if TOOL_NAMESPACES.contains(&s.as_str()) {
                                shadowed_tools.insert(s);
                            }
                        }
                        Some(TokenTree::Punct(d)) if d.as_char() == '$' => {
                            shadowed_tools.extend(TOOL_NAMESPACES.iter().map(|s| (*s).to_owned()));
                        }
                        None | Some(TokenTree::Punct(_)) if !is_macro_def => {
                            shadowed_tools.extend(TOOL_NAMESPACES.iter().map(|s| (*s).to_owned()));
                        }
                        _ => {}
                    }
                } else if in_use {
                    let s = unraw(id);
                    if TOOL_NAMESPACES.contains(&s.as_str()) {
                        shadowed_tools.insert(s);
                    }
                }
                if id == "extern"
                    && matches!(tts.get(i + 1), Some(TokenTree::Ident(n)) if n == "crate")
                {
                    in_extern_crate = true;
                } else if id == "extern"
                    && matches!(tts.get(i + 1), Some(TokenTree::Punct(d)) if d.as_char() == '$')
                {
                    // `extern $c self as clippy;` or `extern $($t)*;`
                    shadowed_tools.extend(TOOL_NAMESPACES.iter().map(|s| (*s).to_owned()));
                } else if !is_macro_def
                    && id == "extern"
                    && !matches!(tts.get(i + 1), Some(TokenTree::Literal(_)))
                {
                    // Invocation supplying `extern` (e.g. `bind!(extern);` for
                    // `($e:ident) => { $e crate self as clippy; }`) can shadow
                    // any tool namespace crate-wide.
                    shadowed_tools.extend(TOOL_NAMESPACES.iter().map(|s| (*s).to_owned()));
                } else if is_macro_def
                    && !in_use
                    && id == "crate"
                    && !matches!(tts.get(i + 1), Some(TokenTree::Punct(p)) if p.as_char() == ':')
                {
                    // `$e crate self as clippy;` inside a macro expansion where
                    // `extern` is forwarded via `$e`.
                    in_extern_crate = true;
                } else if in_extern_crate {
                    let s = unraw(id);
                    if TOOL_NAMESPACES.contains(&s.as_str()) {
                        shadowed_tools.insert(s);
                    }
                }
                if id == "use" {
                    if in_use {
                        *has_dynamic_alias = true;
                    }
                    in_use = true;
                    use_saw_ident = false;
                    suppress_until_brace = false;
                    suppress_until_semi = false;
                } else if !in_use {
                    // In `macro_rules!` expansions ONLY, track non-`use`
                    // declaration headers so expression casts (`x as usize`)
                    // and qualified associated types (`<u8 as Add>::Output`)
                    // don't set `has_as_in_expansion`. Never suppress `as` in
                    // item-level macro invocations (where markers like
                    // `type as case` or `fn foo { as case }` alongside `use`
                    // can assemble split imports), and never skip tokens.
                    let next_is_ident_or_dollar = matches!(
                        tts.get(i + 1),
                        Some(TokenTree::Ident(next)) if next != "as" && next != "use"
                    ) || matches!(
                        tts.get(i + 1),
                        Some(TokenTree::Punct(d)) if d.as_char() == '$'
                    );
                    let next_is_comma =
                        matches!(tts.get(i + 1), Some(TokenTree::Punct(p)) if p.as_char() == ',');
                    if is_macro_def
                        && ((id == "fn" && next_is_ident_or_dollar)
                            || ((id == "impl"
                                || id == "trait"
                                || id == "struct"
                                || id == "enum"
                                || id == "union")
                                && !next_is_comma))
                    {
                        suppress_until_brace = true;
                    } else if is_macro_def
                        && (id == "type" || id == "const" || id == "static" || id == "let")
                        && next_is_ident_or_dollar
                        && !matches!(
                            tts.get(i + 1),
                            Some(TokenTree::Ident(next)) if next == "fn" || next == "unsafe"
                        )
                    {
                        suppress_until_semi = true;
                    } else if id == "as"
                        && (!is_macro_def
                            || !(suppress_bare_as || suppress_until_brace || suppress_until_semi))
                    {
                        // Item-level `as` outside `use ...;` (such as
                        // `pub $u $p as case;` in a macro expansion, or
                        // `bind!(use std::prelude::v1::test; type as case)` in
                        // an invocation).
                        *has_as_in_expansion = true;
                    }
                } else if id == "as" {
                    // Strictly inside `use ...;`: extract `orig as alias`,
                    // `$m as alias`, or `... as $alias` without misclassifying
                    // expression casts like `x as usize` or `$x as $ty`. Any
                    // non-identifier after `as` (such as `as (case)` or
                    // `as $alias`) cannot be resolved statically and fails closed.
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
                                    && orig != "use"
                                {
                                    renames.push((unraw(orig), a));
                                } else if is_macro_def {
                                    wildcard_aliases.insert(a);
                                } else {
                                    // Grouped or malformed source before `as`
                                    // inside `use ...;` in a macro invocation
                                    // (e.g. `bind!(use (test) as case;)`).
                                    *has_dynamic_alias = true;
                                }
                            }
                        }
                        _ => {
                            *has_dynamic_alias = true;
                        }
                    }
                } else {
                    // Two consecutive non-`as` identifiers inside `use ...;`
                    // (e.g. `bind!(use test marker as case;);`) is invalid Rust
                    // `use` syntax and indicates a macro rewriting the source.
                    if i >= 1
                        && let Some(TokenTree::Ident(prev)) = tts.get(i - 1)
                        && prev != "use"
                        && prev != "as"
                    {
                        *has_dynamic_alias = true;
                    }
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
                // Tokens inside a nested macro invocation `foo!(...)` inside a
                // `macro_rules!` expansion are macro arguments, NOT Rust
                // declarations (e.g. `bind!($u $p; type as case)`), so do NOT
                // suppress `as` inside them.
                let is_macro_call_args =
                    i >= 1 && matches!(&tts[i - 1], TokenTree::Punct(p) if p.as_char() == '!');
                if is_macro_call_args
                    && tokens_contain_keyword(&g.stream(), "use")
                    && tokens_contain_keyword(&g.stream(), "as")
                {
                    // Nested macro invocation containing both `use` and `as`
                    // (e.g. `bind!(use test::marker as case;)`) can rewrite the
                    // alias source arbitrarily.
                    *has_dynamic_alias = true;
                }
                let child_is_macro_def = is_macro_def && !is_macro_call_args;
                let child_suppress = if is_macro_call_args {
                    false
                } else if suppress_until_brace && g.delimiter() == Delimiter::Brace {
                    suppress_until_brace = false;
                    true
                } else {
                    suppress_bare_as || suppress_until_semi
                };
                scan_use_tokens(
                    &g.stream(),
                    child_in_use,
                    child_in_use_brace,
                    child_is_macro_def,
                    child_suppress,
                    renames,
                    wildcard_aliases,
                    has_dynamic_alias,
                    mentions_binding_kw,
                    has_as_in_expansion,
                    shadowed_tools,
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

/// Return true if `tokens` contains any `*` punctuation token (recursively
/// inside groups), used to detect glob imports inside `Item::Verbatim` `use`
/// items such as `pub use {::crate::defs::*};`.
pub(super) fn tokens_contain_star(tokens: &proc_macro2::TokenStream) -> bool {
    use proc_macro2::TokenTree;
    for tt in tokens.clone() {
        match tt {
            TokenTree::Punct(p) if p.as_char() == '*' => return true,
            TokenTree::Group(g) if tokens_contain_star(&g.stream()) => return true,
            _ => {}
        }
    }
    false
}

/// Collect non-keyword identifiers appearing inside an `Item::Verbatim`
/// binding item (such as `use {::crate::tools::tokio};`) so local namespace
/// shadowing applies even for forms `syn` parses as `Item::Verbatim`.
pub(super) fn collect_verbatim_bound_idents(
    tokens: &proc_macro2::TokenStream,
    out: &mut BTreeSet<String>,
) {
    use proc_macro2::TokenTree;
    for tt in tokens.clone() {
        match tt {
            TokenTree::Ident(id) => {
                let s = unraw(&id);
                if !matches!(
                    s.as_str(),
                    "pub" | "crate" | "super" | "self" | "use" | "as" | "mod" | "extern" | "_"
                ) {
                    out.insert(s);
                }
            }
            TokenTree::Group(g) => collect_verbatim_bound_idents(&g.stream(), out),
            _ => {}
        }
    }
}

/// Collect metavariable names bound to `:tt` in a `macro_rules!` pattern or
/// token stream (e.g. `$bang:tt`, `$($m:tt)*`).
pub(super) fn collect_tt_metavars(tokens: &proc_macro2::TokenStream, out: &mut BTreeSet<String>) {
    use proc_macro2::TokenTree;
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if let (
            TokenTree::Punct(dollar),
            Some(TokenTree::Ident(name)),
            Some(TokenTree::Punct(colon)),
            Some(TokenTree::Ident(spec)),
        ) = (&tts[i], tts.get(i + 1), tts.get(i + 2), tts.get(i + 3))
            && dollar.as_char() == '$'
            && colon.as_char() == ':'
            && spec == "tt"
        {
            out.insert(unraw(name));
        }
        if let TokenTree::Group(g) = &tts[i] {
            collect_tt_metavars(&g.stream(), out);
        }
    }
}

/// Return true if `tts[..end_idx]` ends with a metavariable `$name` or
/// repetition `$(...)[0..=3 sep tokens]<*|+|?>`.
fn is_preceded_by_metavar_or_rep(tts: &[proc_macro2::TokenTree], end_idx: usize) -> bool {
    use proc_macro2::{Delimiter, TokenTree};
    if end_idx >= 2
        && matches!(
            (&tts[end_idx - 2], &tts[end_idx - 1]),
            (TokenTree::Punct(d), TokenTree::Ident(_)) if d.as_char() == '$'
        )
    {
        return true;
    }
    if end_idx >= 3
        && matches!(&tts[end_idx - 1], TokenTree::Punct(op) if matches!(op.as_char(), '*' | '+' | '?'))
    {
        for sep_len in 0..=3 {
            if end_idx >= 3 + sep_len {
                let dollar_idx = end_idx - 3 - sep_len;
                if matches!(&tts[dollar_idx], TokenTree::Punct(d) if d.as_char() == '$')
                    && matches!(&tts[dollar_idx + 1], TokenTree::Group(g) if g.delimiter() == Delimiter::Parenthesis)
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Return true if `tts[bang_idx]` is `!` in a dynamic metavariable macro
/// invocation (`$m!(...)`, `$m!$args`, `$($p)*!(...)`, `$($p)::*!(...)`,
/// `$($p)...*!(...)`, etc.), supporting up to 3-punctuation Rust separators
/// (`...`, `..=`, `<<=`, `>>=`) and metavariable argument forwarding (`!$args`).
pub(super) fn is_dynamic_macro_bang(tts: &[proc_macro2::TokenTree], bang_idx: usize) -> bool {
    use proc_macro2::TokenTree;
    let Some(TokenTree::Punct(bang)) = tts.get(bang_idx) else {
        return false;
    };
    let valid_rhs = matches!(tts.get(bang_idx + 1), Some(TokenTree::Group(_)))
        || matches!(tts.get(bang_idx + 1), Some(TokenTree::Punct(p)) if p.as_char() == '$');
    bang.as_char() == '!' && valid_rhs && is_preceded_by_metavar_or_rep(tts, bang_idx)
}

/// Return true if a token stream contains ANY `include` (or alias) identifier
/// that is NOT a resolved literal `<name>("...")` invocation (used for
/// item-level macro invocations like `outer!(include);`).
pub(super) fn tokens_contain_unresolved_include_ident(
    tokens: &proc_macro2::TokenStream,
    aliases: &BTreeSet<String>,
    extra: &BTreeSet<String>,
) -> bool {
    let mut has_unresolved_ident = false;
    let mut ignored = false;
    scan_unresolved_include_ref(
        tokens,
        aliases,
        extra,
        &mut has_unresolved_ident,
        &mut ignored,
    );
    has_unresolved_ident
}

/// Return true if a token stream contains an `include` (or alias) identifier
/// that is NOT a resolved literal `<name>("...")` invocation, alongside
/// dispatch punctuation (`!`), metavariables (`$`), or a string literal (e.g.
/// `d!(include, ! ("cases.inc"))`, `load $bang ("cases.inc")`,
/// `include $($m)* ("cases.inc")`, or `d!(include, !, ("cases.inc"))`).
/// Never false-positives on ordinary macros like
/// `calc!($a:expr, $op:tt, $b:expr) => { $a $op ($b) }` or
/// `make!($vis:vis $kind:ident $name:ident) => { $vis $kind $name {} }`.
pub(super) fn tokens_have_unresolved_include_ref(
    tokens: &proc_macro2::TokenStream,
    aliases: &BTreeSet<String>,
    extra: &BTreeSet<String>,
) -> bool {
    let mut has_unresolved_ident = false;
    let mut has_dispatch_context = false;
    scan_unresolved_include_ref(
        tokens,
        aliases,
        extra,
        &mut has_unresolved_ident,
        &mut has_dispatch_context,
    );
    has_unresolved_ident && has_dispatch_context
}

fn scan_unresolved_include_ref(
    tokens: &proc_macro2::TokenStream,
    aliases: &BTreeSet<String>,
    extra: &BTreeSet<String>,
    has_unresolved_ident: &mut bool,
    has_dispatch_context: &mut bool,
) {
    use proc_macro2::TokenTree;
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        match &tts[i] {
            TokenTree::Ident(id) => {
                let name = unraw(id);
                if name == "include" || matches_alias(&name, aliases) || matches_alias(&name, extra)
                {
                    let is_resolved_literal_call = matches!(
                        (tts.get(i + 1), tts.get(i + 2)),
                        (Some(TokenTree::Punct(b)), Some(TokenTree::Group(g)))
                            if b.as_char() == '!' && syn::parse2::<syn::LitStr>(g.stream()).is_ok()
                    );
                    if !is_resolved_literal_call {
                        *has_unresolved_ident = true;
                    }
                }
            }
            TokenTree::Punct(p) if matches!(p.as_char(), '!' | '$') => {
                *has_dispatch_context = true;
            }
            TokenTree::Literal(lit) => {
                if syn::parse2::<syn::LitStr>(proc_macro2::TokenStream::from(TokenTree::Literal(
                    lit.clone(),
                )))
                .is_ok()
                {
                    *has_dispatch_context = true;
                }
            }
            TokenTree::Group(g) => {
                scan_unresolved_include_ref(
                    &g.stream(),
                    aliases,
                    extra,
                    has_unresolved_ident,
                    has_dispatch_context,
                );
            }
            TokenTree::Punct(_) => {}
        }
    }
}

/// Return true if a non-`macro_rules!` macro invocation passes a standalone
/// `!` token (e.g. `inc!(!)` or `inc!(include, !, ("cases.inc"))`), excluding
/// boolean negation (`!x`, `!(...)`) and the never type (`-> !`).
pub(super) fn tokens_contain_standalone_bang(tokens: &proc_macro2::TokenStream) -> bool {
    use proc_macro2::TokenTree;
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if let TokenTree::Punct(p) = &tts[i]
            && p.as_char() == '!'
        {
            let preceded_by_arrow =
                i > 0 && matches!(&tts[i - 1], TokenTree::Punct(prev) if prev.as_char() == '>');
            let followed_by_delim_or_end = match tts.get(i + 1) {
                None => true,
                Some(TokenTree::Punct(next)) => matches!(next.as_char(), ',' | ';'),
                _ => false,
            };
            if !preceded_by_arrow && followed_by_delim_or_end {
                return true;
            }
        }
        if let TokenTree::Group(g) = &tts[i]
            && tokens_contain_standalone_bang(&g.stream())
        {
            return true;
        }
    }
    false
}

/// Collect unqualified names of all `<ident>!(...)`, `<ident>!$args`, and
/// (when the macro expansion contains `!` or accepts `:tt` metavariables
/// capable of supplying `!`) any non-keyword expansion identifier — including
/// raw identifiers (`r#type`), weak keywords (`union`, `macro_rules`), and
/// repetition-separated calls (`inner $(! ($n);)*`).
pub(super) fn collect_macro_callees(tokens: &proc_macro2::TokenStream, out: &mut BTreeSet<String>) {
    use proc_macro2::TokenTree;
    let mut tt_vars = BTreeSet::new();
    collect_tt_metavars(tokens, &mut tt_vars);
    let has_tt = !tt_vars.is_empty();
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
            let arm_can_invoke = has_tt || tokens_contain_bang(&expansion.stream());
            collect_macro_callees_inner(&expansion.stream(), arm_can_invoke, out);
            i += 3;
            continue;
        }
        i += 1;
    }
    if !found_arrow {
        let can_invoke = has_tt || tokens_contain_bang(tokens);
        collect_macro_callees_inner(tokens, can_invoke, out);
    }
}

fn tokens_contain_bang(tokens: &proc_macro2::TokenStream) -> bool {
    use proc_macro2::TokenTree;
    for tt in tokens.clone() {
        match tt {
            TokenTree::Punct(p) if p.as_char() == '!' => return true,
            TokenTree::Group(g) if tokens_contain_bang(&g.stream()) => return true,
            _ => {}
        }
    }
    false
}

fn collect_macro_callees_inner(
    tokens: &proc_macro2::TokenStream,
    can_invoke: bool,
    out: &mut BTreeSet<String>,
) {
    use proc_macro2::TokenTree;
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if let (TokenTree::Ident(id), Some(TokenTree::Punct(bang)), Some(rhs)) =
            (&tts[i], tts.get(i + 1), tts.get(i + 2))
            && bang.as_char() == '!'
            && (matches!(rhs, TokenTree::Group(_))
                || matches!(rhs, TokenTree::Punct(d) if d.as_char() == '$'))
        {
            out.insert(unraw(id));
        } else if can_invoke
            && let TokenTree::Ident(id) = &tts[i]
            && !(i > 0 && matches!(&tts[i - 1], TokenTree::Punct(d) if d.as_char() == '$'))
        {
            let is_nested_macro_def = id == "macro_rules"
                && matches!(
                    (tts.get(i + 1), tts.get(i + 2)),
                    (Some(TokenTree::Punct(b)), Some(TokenTree::Ident(_))) if b.as_char() == '!'
                );
            if is_nested_macro_def {
                continue;
            }
            let raw = id.to_string();
            if !matches!(
                raw.as_str(),
                "fn" | "struct"
                    | "enum"
                    | "impl"
                    | "trait"
                    | "mod"
                    | "if"
                    | "else"
                    | "match"
                    | "while"
                    | "for"
                    | "loop"
                    | "let"
                    | "return"
                    | "pub"
                    | "use"
                    | "type"
                    | "const"
                    | "static"
                    | "where"
                    | "crate"
                    | "super"
                    | "self"
                    | "Self"
                    | "mut"
                    | "ref"
                    | "as"
                    | "in"
                    | "unsafe"
                    | "extern"
                    | "true"
                    | "false"
            ) {
                out.insert(unraw(id));
            }
        }
        if let TokenTree::Group(g) = &tts[i] {
            collect_macro_callees_inner(&g.stream(), can_invoke, out);
        }
    }
}
