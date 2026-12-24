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
    let mut i = 0;
    while i < tts.len() {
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
                if !in_use {
                    // Skip bodies of `fn`/`impl`/`trait`/`struct`/`enum`/`union`
                    // declarations and `type`/`const`/`static`/`let` items so
                    // ordinary expression casts (`x as usize`) and qualified
                    // associated types (`<u8 as Add>::Output`) never count as
                    // item-level `as` renames. Never skip function-pointer
                    // types like `fn()` and never skip past a `use` keyword.
                    let is_fn_decl = id == "fn"
                        && (matches!(tts.get(i + 1), Some(TokenTree::Ident(_)))
                            || matches!(
                                tts.get(i + 1),
                                Some(TokenTree::Punct(d)) if d.as_char() == '$'
                            ));
                    let is_brace_item = is_fn_decl
                        || id == "impl"
                        || id == "trait"
                        || id == "struct"
                        || id == "enum"
                        || id == "union";
                    let is_semi_item =
                        (id == "type" || id == "const" || id == "static" || id == "let")
                            && !matches!(
                                tts.get(i + 1),
                                Some(TokenTree::Ident(next)) if next == "fn" || next == "unsafe"
                            );
                    if is_brace_item {
                        i += 1;
                        while i < tts.len() {
                            match &tts[i] {
                                TokenTree::Ident(next) if next == "use" => break,
                                TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => {
                                    i += 1;
                                    break;
                                }
                                TokenTree::Punct(p) if p.as_char() == ';' => {
                                    i += 1;
                                    break;
                                }
                                _ => i += 1,
                            }
                        }
                        continue;
                    }
                    if is_semi_item {
                        i += 1;
                        while i < tts.len() {
                            match &tts[i] {
                                TokenTree::Ident(next) if next == "use" => break,
                                TokenTree::Punct(p) if p.as_char() == ';' => {
                                    i += 1;
                                    break;
                                }
                                _ => i += 1,
                            }
                        }
                        continue;
                    }
                }
                if id == "use" {
                    if in_use {
                        *has_dynamic_alias = true;
                    }
                    in_use = true;
                    use_saw_ident = false;
                } else if id == "as" {
                    if !in_use {
                        // Item-level `as` outside `use ...;` (such as
                        // `pub $u $p as case;` in a macro expansion, or
                        // `bind!(use std::prelude::v1::test; as case)` in an
                        // invocation).
                        *has_as_in_expansion = true;
                    } else {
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
        i += 1;
    }
    // A `use` fragment without a terminating `;` (e.g.
    // `bind!(use std::prelude::v1::test)` where `bind!` appends `as case;`)
    // can assemble an arbitrary alias across macro definition and invocation.
    if in_use && !in_use_brace {
        *has_dynamic_alias = true;
    }
}

/// Return true if `tts[bang_idx]` is `!` in a dynamic metavariable macro
/// invocation (`$m!(...)`, `$m!$args`, `$($p)*!(...)`, `$($p)::*!(...)`,
/// `$($p)...*!(...)`, etc.), supporting up to 3-punctuation Rust separators
/// (`...`, `..=`, `<<=`, `>>=`) and metavariable argument forwarding (`!$args`).
pub(super) fn is_dynamic_macro_bang(tts: &[proc_macro2::TokenTree], bang_idx: usize) -> bool {
    use proc_macro2::{Delimiter, TokenTree};
    let Some(TokenTree::Punct(bang)) = tts.get(bang_idx) else {
        return false;
    };
    let valid_rhs = matches!(tts.get(bang_idx + 1), Some(TokenTree::Group(_)))
        || matches!(tts.get(bang_idx + 1), Some(TokenTree::Punct(p)) if p.as_char() == '$');
    if bang.as_char() != '!' || !valid_rhs {
        return false;
    }
    if bang_idx >= 2
        && matches!(
            (&tts[bang_idx - 2], &tts[bang_idx - 1]),
            (TokenTree::Punct(d), TokenTree::Ident(_)) if d.as_char() == '$'
        )
    {
        return true;
    }
    if bang_idx >= 3
        && matches!(&tts[bang_idx - 1], TokenTree::Punct(op) if matches!(op.as_char(), '*' | '+' | '?'))
    {
        for sep_len in 0..=3 {
            if bang_idx >= 3 + sep_len {
                let dollar_idx = bang_idx - 3 - sep_len;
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

/// Return true if `tts[idx..]` is a split metavariable macro call where `!`
/// itself is forwarded via a metavariable: `$m $bang (...)`, `$m $bang $args`,
/// or `include $bang (...)`.
pub(super) fn is_split_metavar_macro_call(tts: &[proc_macro2::TokenTree], idx: usize) -> bool {
    use proc_macro2::TokenTree;
    // `$m $bang <Group|$args>`
    if let (
        Some(TokenTree::Punct(d1)),
        Some(TokenTree::Ident(_)),
        Some(TokenTree::Punct(d2)),
        Some(TokenTree::Ident(_)),
        Some(rhs),
    ) = (
        tts.get(idx),
        tts.get(idx + 1),
        tts.get(idx + 2),
        tts.get(idx + 3),
        tts.get(idx + 4),
    ) && d1.as_char() == '$'
        && d2.as_char() == '$'
        && (matches!(rhs, TokenTree::Group(_))
            || matches!(rhs, TokenTree::Punct(d3) if d3.as_char() == '$'))
    {
        return true;
    }
    // `include $bang <Group|$args>`
    if let (
        Some(TokenTree::Ident(id)),
        Some(TokenTree::Punct(d)),
        Some(TokenTree::Ident(_)),
        Some(rhs),
    ) = (
        tts.get(idx),
        tts.get(idx + 1),
        tts.get(idx + 2),
        tts.get(idx + 3),
    ) && unraw(id) == "include"
        && d.as_char() == '$'
        && (matches!(rhs, TokenTree::Group(_))
            || matches!(rhs, TokenTree::Punct(d2) if d2.as_char() == '$'))
    {
        return true;
    }
    false
}
