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
            if matches!(tts.get(next), Some(TokenTree::Punct(d)) if d.as_char() == '$') {
                return true;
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
                false,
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
            false,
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
    suppress_bare_as: bool,
    renames: &mut Vec<(String, String)>,
    wildcard_aliases: &mut BTreeSet<String>,
    has_dynamic_alias: &mut bool,
    mentions_binding_kw: &mut bool,
    has_as_in_expansion: &mut bool,
) {
    use proc_macro2::{Delimiter, TokenTree};
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    let mut use_saw_ident = in_use_brace;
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
                    suppress_until_brace = false;
                    suppress_until_semi = false;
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
                if id == "use" {
                    if in_use {
                        *has_dynamic_alias = true;
                    }
                    in_use = true;
                    use_saw_ident = false;
                    suppress_until_brace = false;
                    suppress_until_semi = false;
                } else if !in_use {
                    // Track non-`use` declaration headers so expression casts
                    // (`x as usize`) and qualified associated types
                    // (`<u8 as Add>::Output`) don't set `has_as_in_expansion`,
                    // while NEVER skipping any token or group during `use`
                    // scanning.
                    let next_is_ident_or_dollar =
                        matches!(tts.get(i + 1), Some(TokenTree::Ident(_)))
                            || matches!(
                                tts.get(i + 1),
                                Some(TokenTree::Punct(d)) if d.as_char() == '$'
                            );
                    let next_is_comma =
                        matches!(tts.get(i + 1), Some(TokenTree::Punct(p)) if p.as_char() == ',');
                    if (id == "fn" && next_is_ident_or_dollar)
                        || ((id == "impl"
                            || id == "trait"
                            || id == "struct"
                            || id == "enum"
                            || id == "union")
                            && !next_is_comma)
                    {
                        suppress_until_brace = true;
                    } else if (id == "type" || id == "const" || id == "static" || id == "let")
                        && next_is_ident_or_dollar
                        && !matches!(
                            tts.get(i + 1),
                            Some(TokenTree::Ident(next)) if next == "fn" || next == "unsafe"
                        )
                    {
                        suppress_until_semi = true;
                    } else if id == "as"
                        && !(suppress_bare_as || suppress_until_brace || suppress_until_semi)
                    {
                        // Item-level `as` outside `use ...;` (such as
                        // `pub $u $p as case;` in a macro expansion, or
                        // `bind!(use std::prelude::v1::test; as case)` in an
                        // invocation).
                        *has_as_in_expansion = true;
                    }
                } else if id == "as" {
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
                } else {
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
                let child_suppress = if suppress_until_brace && g.delimiter() == Delimiter::Brace {
                    suppress_until_brace = false;
                    true
                } else {
                    suppress_bare_as || suppress_until_semi
                };
                scan_use_tokens(
                    &g.stream(),
                    child_in_use,
                    child_in_use_brace,
                    is_macro_def,
                    child_suppress,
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

fn stream_uses_tt_var(tokens: &proc_macro2::TokenStream, tt_vars: &BTreeSet<String>) -> bool {
    use proc_macro2::TokenTree;
    let tts: Vec<TokenTree> = tokens.clone().into_iter().collect();
    for i in 0..tts.len() {
        if let (TokenTree::Punct(dollar), Some(TokenTree::Ident(name))) = (&tts[i], tts.get(i + 1))
            && dollar.as_char() == '$'
            && tt_vars.contains(&unraw(name))
        {
            return true;
        }
        if let TokenTree::Group(g) = &tts[i]
            && stream_uses_tt_var(&g.stream(), tt_vars)
        {
            return true;
        }
    }
    false
}

/// If `tts[..end_idx]` ends with a metavariable `$name` or repetition
/// `$(...)[0..=3 sep tokens]<*|+|?>`, return `Some((start_idx, matches_tt))`
/// where `matches_tt` is true when `tt_vars` is `None` or the matched
/// metavariable/repetition references a `:tt` metavariable.
pub(super) fn preceding_metavar_or_rep(
    tts: &[proc_macro2::TokenTree],
    end_idx: usize,
    tt_vars: Option<&BTreeSet<String>>,
) -> Option<(usize, bool)> {
    use proc_macro2::{Delimiter, TokenTree};
    // `$ident`
    if end_idx >= 2
        && let (TokenTree::Punct(d), TokenTree::Ident(name)) =
            (&tts[end_idx - 2], &tts[end_idx - 1])
        && d.as_char() == '$'
    {
        let is_tt = tt_vars.is_none_or(|vars| vars.contains(&unraw(name)));
        return Some((end_idx - 2, is_tt));
    }
    // `$(...)[0..=3 sep tokens]<*|+|?>`
    if end_idx >= 3
        && matches!(&tts[end_idx - 1], TokenTree::Punct(op) if matches!(op.as_char(), '*' | '+' | '?'))
    {
        for sep_len in 0..=3 {
            if end_idx >= 3 + sep_len {
                let dollar_idx = end_idx - 3 - sep_len;
                if matches!(&tts[dollar_idx], TokenTree::Punct(d) if d.as_char() == '$')
                    && let TokenTree::Group(g) = &tts[dollar_idx + 1]
                    && g.delimiter() == Delimiter::Parenthesis
                {
                    let is_tt = tt_vars.is_none_or(|vars| stream_uses_tt_var(&g.stream(), vars));
                    return Some((dollar_idx, is_tt));
                }
            }
        }
    }
    None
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
    bang.as_char() == '!' && valid_rhs && preceding_metavar_or_rep(tts, bang_idx, None).is_some()
}

/// Return true if `tts[rhs_idx]` is the argument group (or `:tt` metavar) of a
/// split metavariable macro call where `!` itself is forwarded via a `:tt`
/// metavariable or repetition:
/// - `include $bang (...)`, `load $bang (...)`, `include $($m)* (...)`
/// - `$m $bang (...)`, `$m $($b)* (...)`, `$($m)::* $bang (...)`
///
/// Requires the forwarded `!` metavariable to be bound to `:tt` so ordinary
/// macros like `($vis:vis $kind:ident $name:ident) => { $vis $kind $name {} }`
/// or `($a:expr, $op:tt, $b:expr) => { $a $op $b }` never false-positive.
pub(super) fn is_split_metavar_macro_call(
    tts: &[proc_macro2::TokenTree],
    rhs_idx: usize,
    tt_vars: &BTreeSet<String>,
    aliases: &BTreeSet<String>,
    extra: &BTreeSet<String>,
) -> bool {
    use proc_macro2::TokenTree;
    let rhs_is_group = matches!(tts.get(rhs_idx), Some(TokenTree::Group(_)));
    let rhs_is_tt_metavar = matches!(
        (tts.get(rhs_idx), tts.get(rhs_idx + 1)),
        (Some(TokenTree::Punct(d)), Some(TokenTree::Ident(n)))
            if d.as_char() == '$' && tt_vars.contains(&unraw(n))
    );
    if !rhs_is_group && !rhs_is_tt_metavar {
        return false;
    }
    let Some((bang_start, true)) = preceding_metavar_or_rep(tts, rhs_idx, Some(tt_vars)) else {
        return false;
    };
    // `include $bang <Group|$tt>` / `load $bang <Group|$tt>` / `include $($m)* <Group|$tt>`
    if bang_start > 0
        && let TokenTree::Ident(id) = &tts[bang_start - 1]
    {
        let name = unraw(id);
        if name == "include" || matches_alias(&name, aliases) || matches_alias(&name, extra) {
            return true;
        }
    }
    // `$m $bang <Group>` / `$($m)::* $bang <Group>` (require literal Group on
    // RHS so `$a $op $b` expressions with `:tt` never false-positive; generic
    // `$m $bang $args` calls are caught via `tokens_contain_standalone_bang`).
    rhs_is_group && preceding_metavar_or_rep(tts, bang_start, None).is_some()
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
