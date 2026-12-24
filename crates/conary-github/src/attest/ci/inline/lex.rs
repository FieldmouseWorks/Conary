//! Pure lexical helpers for inline Rust test scanning (`super`).

pub(super) fn strip_raw(tok: &str) -> &str {
    tok.strip_prefix("r#").unwrap_or(tok)
}

/// Whether `attr` (the text inside `#[...]`) marks a test-only item:
/// - `#[cfg(test)]` or `#[cfg(all(..., test, ...))]` (never `#[cfg_attr(test, cfg(test))]`,
///   which leaves the item compiled in production when `not(test)`),
/// - `#[test]` or `#[path::to::test(...)]`,
/// - `#[cfg_attr(pred, ..., test, ...)]` where an applied attribute is a test
///   entry attribute (including `#[cfg_attr(all(), test)]` and `#[cfg_attr(test, test)]`,
///   excluding `not(test)`).
pub(super) fn is_test_attr(attr: &str) -> bool {
    let tokens = attr_tokens(attr);
    is_test_attr_tokens(&tokens)
}

fn is_test_attr_tokens(tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return false;
    }
    if is_test_path_attr(tokens) {
        return true;
    }
    let head = strip_raw(&tokens[0]);
    if head == "cfg"
        && tokens.get(1).map(String::as_str) == Some("(")
        && tokens.last().map(String::as_str) == Some(")")
    {
        return cfg_implies_test(&tokens[2..tokens.len() - 1]);
    }
    if head == "cfg_attr"
        && tokens.get(1).map(String::as_str) == Some("(")
        && tokens.last().map(String::as_str) == Some(")")
    {
        let inner = &tokens[2..tokens.len() - 1];
        let parts = split_top_level_commas(inner);
        if parts.len() >= 2 && cfg_allows_test(parts[0]) {
            // Only test-entry attributes (`test`, `*::test`, or nested
            // `cfg_attr(..., test)`) make the item a test; `cfg_attr(test,
            // cfg(test))` or `cfg_attr(test, allow(...))` still compiles the
            // item in production when `not(test)`!
            return parts[1..].iter().any(|attr| is_test_entry_tokens(attr));
        }
    }
    false
}

fn is_test_entry_tokens(tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return false;
    }
    if is_test_path_attr(tokens) {
        return true;
    }
    if strip_raw(&tokens[0]) == "cfg_attr"
        && tokens.get(1).map(String::as_str) == Some("(")
        && tokens.last().map(String::as_str) == Some(")")
    {
        let inner = &tokens[2..tokens.len() - 1];
        let parts = split_top_level_commas(inner);
        if parts.len() >= 2 && cfg_allows_test(parts[0]) {
            return parts[1..].iter().any(|attr| is_test_entry_tokens(attr));
        }
    }
    false
}

fn is_test_path_attr(tokens: &[String]) -> bool {
    let mut i = 0;
    let mut last_ident: Option<&str> = None;
    while i < tokens.len() {
        if tokens[i] == "::" {
            i += 1;
            continue;
        }
        if is_ident(&tokens[i]) {
            last_ident = Some(strip_raw(&tokens[i]));
            i += 1;
            if i < tokens.len() && tokens[i] == "::" {
                continue;
            }
            break;
        }
        return false;
    }
    if last_ident != Some("test") {
        return false;
    }
    i == tokens.len()
        || (tokens.get(i).map(String::as_str) == Some("(")
            && tokens.last().map(String::as_str) == Some(")"))
}

/// True when a `cfg(...)` predicate guarantees `cfg(test)` holds:
/// either `test` directly, or `all(...)` containing a sub-predicate that
/// guarantees `test`. `not(...)` and `any(...)` never guarantee `test`.
fn cfg_implies_test(tokens: &[String]) -> bool {
    if tokens.len() == 1 && strip_raw(&tokens[0]) == "test" {
        return true;
    }
    if tokens.first().map(|s| strip_raw(s)) == Some("all")
        && tokens.get(1).map(String::as_str) == Some("(")
        && tokens.last().map(String::as_str) == Some(")")
    {
        let inner = &tokens[2..tokens.len() - 1];
        for arg in split_top_level_commas(inner) {
            if cfg_implies_test(arg) {
                return true;
            }
        }
    }
    false
}

/// True when a `cfg_attr` predicate can hold under `cfg(test)` (including
/// `test`, `all()`, `all(test, ...)`, `any(test, ...)`, or platform cfgs),
/// rejecting only predicates that explicitly forbid `test` (`not(test)` or
/// `any()`).
fn cfg_allows_test(tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return false;
    }
    let head = strip_raw(&tokens[0]);
    if head == "not"
        && tokens.get(1).map(String::as_str) == Some("(")
        && tokens.last().map(String::as_str) == Some(")")
    {
        let inner = &tokens[2..tokens.len() - 1];
        return !cfg_implies_test(inner);
    }
    if head == "any"
        && tokens.get(1).map(String::as_str) == Some("(")
        && tokens.last().map(String::as_str) == Some(")")
    {
        let inner = &tokens[2..tokens.len() - 1];
        let parts = split_top_level_commas(inner);
        return parts.iter().any(|p| cfg_allows_test(p));
    }
    if head == "all"
        && tokens.get(1).map(String::as_str) == Some("(")
        && tokens.last().map(String::as_str) == Some(")")
    {
        let inner = &tokens[2..tokens.len() - 1];
        let parts = split_top_level_commas(inner);
        // `all()` is unconditionally true in Rust!
        return parts.iter().all(|p| cfg_allows_test(p));
    }
    true
}

fn split_top_level_commas(tokens: &[String]) -> Vec<&[String]> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok.as_str() {
            "(" => depth += 1,
            ")" => depth = depth.saturating_sub(1),
            "," if depth == 0 => {
                if start < idx {
                    parts.push(&tokens[start..idx]);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < tokens.len() {
        parts.push(&tokens[start..]);
    }
    parts
}

/// Tokenize the inside of `#[...]` skipping comments and whitespace.
fn attr_tokens(s: &str) -> Vec<String> {
    let bytes = s.as_bytes();
    let end = bytes.len();
    let mut i = 0;
    let mut out = Vec::new();
    while i < end {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if b == b'/' && i + 1 < end && bytes[i + 1] == b'/' {
            i = skip_line(bytes, i, end);
        } else if b == b'/' && i + 1 < end && bytes[i + 1] == b'*' {
            i = skip_block_comment(bytes, i, end);
        } else if b == b':' && i + 1 < end && bytes[i + 1] == b':' {
            out.push("::".into());
            i += 2;
        } else if matches!(b, b'(' | b')' | b',' | b'=') {
            out.push((b as char).to_string());
            i += 1;
        } else if b == b'"' {
            let next = skip_string(bytes, i, end);
            out.push(s[i..next].to_owned());
            i = next;
        } else if is_ident_start_at(s, i, end) {
            let next = skip_ident_or_prefixed_literal(s, i, end);
            out.push(s[i..next].to_owned());
            i = next;
        } else {
            let len = next_char_len(s, i, end);
            out.push(s[i..i + len].to_owned());
            i += len;
        }
    }
    out
}

/// If `header` is `[pub[(...)]] [unsafe] mod <ident>`, return `<ident>`.
pub(super) fn parse_mod_header(header: &str) -> Option<String> {
    let tokens = header_words(header);
    let mut i = 0;
    if tokens.get(i).map(String::as_str) == Some("pub") {
        i += 1;
    }
    if tokens.get(i).map(String::as_str) == Some("unsafe") {
        i += 1;
    }
    if tokens.get(i).map(String::as_str) == Some("mod")
        && let Some(name) = tokens.get(i + 1)
        && is_ident(name)
        && i + 2 == tokens.len()
    {
        return Some(name.clone());
    }
    None
}

/// Best-effort `(kind, name)` for named items (`fn`, `mod`, `const`, `static`,
/// `struct`, `enum`, `union`, `trait`, `type`, `macro_rules!`) so per-item
/// deletion and in-place replacement tracking distinguishes editing an item
/// from removing a helper item.
pub(super) fn parse_item_identity(header: &str) -> Option<(String, String)> {
    let words = header_words(header);
    let mut i = 0;
    while let Some(w) = words.get(i).map(String::as_str) {
        if matches!(w, "pub" | "default" | "async" | "unsafe" | "extern") {
            i += 1;
            if w == "extern" && words.get(i).is_some_and(|s| s.starts_with('"')) {
                i += 1;
            }
            continue;
        }
        if w == "const" && words.get(i + 1).map(String::as_str) == Some("fn") {
            i += 1;
            continue;
        }
        break;
    }
    let kind = words.get(i)?.as_str();
    if kind == "macro_rules"
        && words.get(i + 1).map(String::as_str) == Some("!")
        && let Some(name) = words.get(i + 2)
        && is_ident(name)
    {
        return Some(("macro_rules!".to_owned(), name.clone()));
    }
    if matches!(
        kind,
        "fn" | "mod" | "const" | "static" | "struct" | "enum" | "union" | "trait" | "type"
    ) && let Some(name) = words.get(i + 1)
        && is_ident(name)
    {
        return Some((kind.to_owned(), name.clone()));
    }
    None
}

pub(super) fn continues_past_brace(header: &str) -> bool {
    let words = header_words(header);
    let mut i = 0;
    if words.get(i).map(String::as_str) == Some("pub") {
        i += 1;
    }
    if words.get(i).map(String::as_str) == Some("unsafe") {
        i += 1;
    }
    match words.get(i).map(String::as_str) {
        Some("use") => true,
        Some("const") => {
            words.get(i + 1).map(String::as_str) != Some("fn")
                && has_assignment_before_brace(header)
        }
        Some("static" | "type") => has_assignment_before_brace(header),
        _ => false,
    }
}

fn has_assignment_before_brace(header: &str) -> bool {
    let bytes = header.as_bytes();
    let end = bytes.len();
    let mut i = 0;
    while i < end {
        let b = bytes[i];
        if b == b'/' && i + 1 < end && bytes[i + 1] == b'/' {
            i = skip_line(bytes, i, end);
        } else if b == b'/' && i + 1 < end && bytes[i + 1] == b'*' {
            i = skip_block_comment(bytes, i, end);
        } else if b == b'"' {
            i = skip_string(bytes, i, end);
        } else if b == b'\'' {
            i = skip_char_or_lifetime(header, i, end);
        } else if is_ident_start_at(header, i, end) {
            i = skip_ident_or_prefixed_literal(header, i, end);
        } else if b == b'(' {
            i = skip_delimited(header, i, end, b'(', b')');
        } else if b == b'[' {
            i = skip_delimited(header, i, end, b'[', b']');
        } else if b == b'=' {
            return true;
        } else {
            i += next_char_len(header, i, end);
        }
    }
    false
}

/// Top-level identifier/punctuation words of an item header, skipping comments
/// and parenthesized/bracketed groups (such as `pub(crate)`).
fn header_words(s: &str) -> Vec<String> {
    let bytes = s.as_bytes();
    let end = bytes.len();
    let mut i = 0;
    let mut out = Vec::new();
    while i < end {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if b == b'/' && i + 1 < end && bytes[i + 1] == b'/' {
            i = skip_line(bytes, i, end);
        } else if b == b'/' && i + 1 < end && bytes[i + 1] == b'*' {
            i = skip_block_comment(bytes, i, end);
        } else if b == b'(' {
            i = skip_delimited(s, i, end, b'(', b')');
        } else if b == b'[' {
            i = skip_delimited(s, i, end, b'[', b']');
        } else if b == b'"' {
            let next = skip_string(bytes, i, end);
            out.push(s[i..next].to_owned());
            i = next;
        } else if is_ident_start_at(s, i, end) {
            let next = skip_ident_or_prefixed_literal(s, i, end);
            out.push(s[i..next].to_owned());
            i = next;
        } else {
            let len = next_char_len(s, i, end);
            out.push(s[i..i + len].to_owned());
            i += len;
        }
    }
    out
}

pub(super) fn is_ident(s: &str) -> bool {
    let s = strip_raw(s);
    let mut chars = s.chars();
    chars.next().is_some_and(is_ident_start_char) && chars.all(is_ident_continue_char)
}

fn is_ident_start_char(c: char) -> bool {
    c == '_' || c.is_alphabetic()
}

/// Unicode identifier continuation: ASCII/Unicode alphanumerics, `_`, and
/// Unicode combining marks (e.g. U+0301 in decomposed `cafe\u{301}`).
fn is_ident_continue_char(c: char) -> bool {
    c == '_'
        || c.is_alphanumeric()
        || matches!(
            c as u32,
            0x0300..=0x036F
                | 0x0483..=0x0489
                | 0x0591..=0x05BD
                | 0x05BF
                | 0x05C1..=0x05C2
                | 0x05C4..=0x05C5
                | 0x05C7
                | 0x0610..=0x061A
                | 0x064B..=0x065F
                | 0x0670
                | 0x1AB0..=0x1AFF
                | 0x1DC0..=0x1DFF
                | 0x20D0..=0x20FF
                | 0xFE20..=0xFE2F
                | 0x200C..=0x200D
        )
}

pub(super) fn is_ident_start_at(src: &str, i: usize, end: usize) -> bool {
    src[i..end].chars().next().is_some_and(is_ident_start_char)
}

pub(super) fn next_char_len(src: &str, i: usize, end: usize) -> usize {
    src[i..end].chars().next().map_or(1, char::len_utf8)
}

pub(super) fn is_outer_doc_line(bytes: &[u8], i: usize, end: usize) -> bool {
    i + 2 < end
        && bytes[i] == b'/'
        && bytes[i + 1] == b'/'
        && bytes[i + 2] == b'/'
        && (i + 3 >= end || bytes[i + 3] != b'/')
}

pub(super) fn is_outer_doc_block(bytes: &[u8], i: usize, end: usize) -> bool {
    i + 3 < end
        && bytes[i] == b'/'
        && bytes[i + 1] == b'*'
        && bytes[i + 2] == b'*'
        && bytes[i + 3] != b'*'
        && bytes[i + 3] != b'/'
}

/// If `src[i..end]` starts an inner (`#! [ ... ]`) or outer (`# [ ... ]`)
/// attribute (allowing whitespace/comments between `#`, `!`, and `[`), returns
/// `Some((is_inner, open_bracket_offset))`.
pub(super) fn match_attribute_start(src: &str, i: usize, end: usize) -> Option<(bool, usize)> {
    let bytes = src.as_bytes();
    if i >= end || bytes[i] != b'#' {
        return None;
    }
    let after_hash = skip_ws_and_any_comments(src, i + 1, end);
    if after_hash >= end {
        return None;
    }
    if bytes[after_hash] == b'!' {
        let after_bang = skip_ws_and_any_comments(src, after_hash + 1, end);
        if after_bang < end && bytes[after_bang] == b'[' {
            return Some((true, after_bang));
        }
        return None;
    }
    if bytes[after_hash] == b'[' {
        return Some((false, after_hash));
    }
    None
}

/// Skip whitespace and non-outer-doc comments (`//`, `//!`, `/*...*/`, `/*!...*/`).
pub(super) fn skip_ws_and_plain_comments(src: &str, mut i: usize, end: usize) -> usize {
    let bytes = src.as_bytes();
    while i < end {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes[i] == b'/' && i + 1 < end && bytes[i + 1] == b'/' {
            if is_outer_doc_line(bytes, i, end) {
                break;
            }
            i = skip_line(bytes, i, end);
        } else if bytes[i] == b'/' && i + 1 < end && bytes[i + 1] == b'*' {
            if is_outer_doc_block(bytes, i, end) {
                break;
            }
            i = skip_block_comment(bytes, i, end);
        } else {
            break;
        }
    }
    i
}

fn skip_ws_and_any_comments(src: &str, mut i: usize, end: usize) -> usize {
    let bytes = src.as_bytes();
    while i < end {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes[i] == b'/' && i + 1 < end && bytes[i + 1] == b'/' {
            i = skip_line(bytes, i, end);
        } else if bytes[i] == b'/' && i + 1 < end && bytes[i + 1] == b'*' {
            i = skip_block_comment(bytes, i, end);
        } else {
            break;
        }
    }
    i
}

pub(super) fn skip_line(bytes: &[u8], mut i: usize, end: usize) -> usize {
    while i < end && bytes[i] != b'\n' {
        i += 1;
    }
    if i < end { i + 1 } else { end }
}

pub(super) fn skip_block_comment(bytes: &[u8], i: usize, end: usize) -> usize {
    let mut j = i + 2;
    let mut depth = 1usize;
    while j + 1 < end && depth > 0 {
        if bytes[j] == b'/' && bytes[j + 1] == b'*' {
            depth += 1;
            j += 2;
        } else if bytes[j] == b'*' && bytes[j + 1] == b'/' {
            depth -= 1;
            j += 2;
        } else {
            j += 1;
        }
    }
    if depth == 0 { j } else { end }
}

pub(super) fn skip_string(bytes: &[u8], i: usize, end: usize) -> usize {
    let mut j = i + 1;
    while j < end {
        if bytes[j] == b'\\' {
            j = (j + 2).min(end);
        } else if bytes[j] == b'"' {
            return j + 1;
        } else {
            j += 1;
        }
    }
    end
}

fn skip_raw_string(bytes: &[u8], i: usize, end: usize) -> Option<usize> {
    let mut j = i;
    let mut hashes = 0usize;
    while j < end && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j >= end || bytes[j] != b'"' {
        return None;
    }
    j += 1;
    while j < end {
        if bytes[j] == b'"' {
            let mut k = j + 1;
            let mut matched = 0;
            while k < end && matched < hashes && bytes[k] == b'#' {
                matched += 1;
                k += 1;
            }
            if matched == hashes {
                return Some(k);
            }
        }
        j += 1;
    }
    Some(end)
}

pub(super) fn skip_char_or_lifetime(src: &str, i: usize, end: usize) -> usize {
    let bytes = src.as_bytes();
    let mut j = i + 1;
    if j >= end {
        return end;
    }
    if bytes[j] == b'\\' {
        j += 1;
        if j < end {
            j += 1;
        }
        while j < end && bytes[j] != b'\'' && bytes[j] != b'\n' {
            j += 1;
        }
        return if j < end && bytes[j] == b'\'' {
            j + 1
        } else {
            j
        };
    }
    if let Some(ch) = src[j..end].chars().next()
        && ch != '\''
        && ch != '\n'
        && ch != '\r'
    {
        let after = j + ch.len_utf8();
        if after < end && bytes[after] == b'\'' {
            return after + 1;
        }
    }
    while let Some(ch) = src[j..end].chars().next()
        && is_ident_continue_char(ch)
    {
        j += ch.len_utf8();
    }
    j
}

pub(super) fn skip_ident_or_prefixed_literal(src: &str, i: usize, end: usize) -> usize {
    let bytes = src.as_bytes();
    let mut j = i;
    while let Some(ch) = src[j..end].chars().next()
        && is_ident_continue_char(ch)
    {
        j += ch.len_utf8();
    }
    let word = &src[i..j];
    if matches!(word, "r" | "br" | "cr")
        && let Some(next) = skip_raw_string(bytes, j, end)
    {
        return next;
    }
    if matches!(word, "b" | "c") && j < end && bytes[j] == b'"' {
        return skip_string(bytes, j, end);
    }
    if word == "b" && j < end && bytes[j] == b'\'' {
        return skip_char_or_lifetime(src, j, end);
    }
    if word == "r" && j < end && bytes[j] == b'#' {
        j += 1;
        while let Some(ch) = src[j..end].chars().next()
            && is_ident_continue_char(ch)
        {
            j += ch.len_utf8();
        }
    }
    j
}

pub(super) fn skip_delimited(src: &str, i: usize, end: usize, open: u8, close: u8) -> usize {
    let bytes = src.as_bytes();
    let mut j = i + 1;
    let mut depth = 1usize;
    while j < end && depth > 0 {
        let b = bytes[j];
        if b == b'/' && j + 1 < end && bytes[j + 1] == b'/' {
            j = skip_line(bytes, j, end);
        } else if b == b'/' && j + 1 < end && bytes[j + 1] == b'*' {
            j = skip_block_comment(bytes, j, end);
        } else if b == b'"' {
            j = skip_string(bytes, j, end);
        } else if b == b'\'' {
            j = skip_char_or_lifetime(src, j, end);
        } else if is_ident_start_at(src, j, end) {
            j = skip_ident_or_prefixed_literal(src, j, end);
        } else if b == open {
            depth += 1;
            j += 1;
        } else if b == close {
            depth -= 1;
            j += 1;
        } else {
            j += next_char_len(src, j, end);
        }
    }
    j
}
