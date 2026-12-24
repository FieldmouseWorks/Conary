//! Inline Rust test extraction for negative-run planning (`docs/ci-attestation.md`).
//!
//! Pure lexical scanning over git blob bytes: no candidate code, macros, or
//! external parsers run. Extracts inline test items (`#[cfg(test)]`,
//! `#[cfg(all(..., test, ...))]`, `#[test]`, `#[*::test]`) while leaving
//! external `mod foo;` declarations untouched for `removal.rs`.

use std::collections::HashMap;
use std::ops::Range;

/// What changed in a non-test `.rs` file between `base` and `head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Analysis {
    /// Whether `head` adds or modifies at least one inline test item compared
    /// to `base` (pure deletions and identical items do not count).
    pub(super) adds_tests: bool,
    /// Whether `head` removed all inline test items that existed in `base`,
    /// which could break old code referencing a test helper.
    pub(super) removes_all_tests: bool,
    /// Whether any non-test code in the file changed.
    pub(super) changes_non_test: bool,
    /// When inline test items changed (added, edited, or deleted), the file
    /// formed from `base`'s non-test code spliced with `head`'s inline test
    /// items. `None` when inline tests are unchanged.
    pub(super) spliced: Option<String>,
}

/// Whether `src` contains at least one inline test item.
pub(super) fn has_inline_tests(src: &str) -> bool {
    !scan_file(src).items.is_empty()
}

/// An inline test item and the inline module path enclosing it (`[]` for file root).
#[derive(Debug, Clone, PartialEq, Eq)]
struct InlineItem {
    scope: Vec<String>,
    span: Range<usize>,
}

/// A non-test inline `mod <name> { ... }` block, recording where new inline
/// tests for that scope should be inserted (right before its closing `}`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ModBlock {
    scope: Vec<String>,
    close_brace: usize,
}

/// Compare `base` and `head` versions of a non-test `.rs` file.
/// Fails closed if `head` places inline tests inside a nested module scope
/// that did not exist in `base`.
pub(super) fn analyze(base: &str, head: &str) -> Result<Analysis, String> {
    let base_scan = scan_file(base);
    let head_scan = scan_file(head);

    let base_non_test = strip_spans(base, &base_scan.items);
    let head_non_test = strip_spans(head, &head_scan.items);
    let changes_non_test = base_non_test != head_non_test;

    let base_items: Vec<(&[String], &str)> = base_scan
        .items
        .iter()
        .map(|i| (i.scope.as_slice(), &base[i.span.clone()]))
        .collect();
    let head_items: Vec<(&[String], &str)> = head_scan
        .items
        .iter()
        .map(|i| (i.scope.as_slice(), &head[i.span.clone()]))
        .collect();

    if base_items == head_items {
        return Ok(Analysis {
            adds_tests: false,
            removes_all_tests: false,
            changes_non_test,
            spliced: None,
        });
    }

    // Count multiset of base inline test items so pure deletions or reordering
    // of identical items do not trigger a negative run on their own.
    let mut base_counts: HashMap<(&[String], &str), usize> = HashMap::new();
    for &entry in &base_items {
        *base_counts.entry(entry).or_default() += 1;
    }
    let mut adds_tests = false;
    for &entry in &head_items {
        match base_counts.get_mut(&entry) {
            Some(left) if *left > 0 => *left -= 1,
            _ => {
                adds_tests = true;
                break;
            }
        }
    }

    let removes_all_tests = !base_items.is_empty() && head_items.is_empty();
    let spliced = splice(base, &base_scan, head, &head_scan)?;
    Ok(Analysis {
        adds_tests,
        removes_all_tests,
        changes_non_test,
        spliced: Some(spliced),
    })
}

/// Build `base`'s non-test code with `head`'s inline test items inserted into
/// their matching module scopes. Refuses if `head` places an inline test in a
/// nested module scope that did not exist in `base` (never relocates it to the
/// file root where `super::` would resolve to the wrong module).
fn splice(base: &str, base_scan: &Scan, head: &str, head_scan: &Scan) -> Result<String, String> {
    // Map each scope to the closing-brace offset in `base`.
    let scope_close: HashMap<&[String], usize> = base_scan
        .mods
        .iter()
        .map(|m| (m.scope.as_slice(), m.close_brace))
        .collect();

    // Group head inline test snippets by their target insertion offset in `base`.
    let mut insertions: HashMap<usize, Vec<&str>> = HashMap::new();
    for item in &head_scan.items {
        let pos =
            if item.scope.is_empty() {
                base.len()
            } else {
                scope_close.get(item.scope.as_slice()).copied().ok_or_else(|| {
                format!(
                    "inline test in new nested module `{}` cannot be safely spliced onto base",
                    item.scope.join("::")
                )
            })?
            };
        insertions
            .entry(pos)
            .or_default()
            .push(&head[item.span.clone()]);
    }

    // Collect edits: remove base inline test spans, and insert head inline test
    // items at their target offsets. Because removals are non-overlapping and
    // never contain a module's own closing brace, we can walk `base` linearly.
    let mut removed: Vec<Range<usize>> = base_scan.items.iter().map(|i| i.span.clone()).collect();
    removed.sort_by_key(|r| r.start);

    let mut insert_points: Vec<usize> = insertions.keys().copied().collect();
    insert_points.sort_unstable();

    let mut out = String::with_capacity(base.len() + head.len() / 2);
    let mut cursor = 0usize;
    let mut rem_idx = 0usize;
    let mut ins_idx = 0usize;

    while cursor <= base.len() {
        // Emit any insertions scheduled at `cursor`.
        if ins_idx < insert_points.len() && insert_points[ins_idx] == cursor {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            for snippet in &insertions[&cursor] {
                out.push_str(snippet);
                if !snippet.ends_with('\n') {
                    out.push('\n');
                }
            }
            ins_idx += 1;
            continue;
        }
        if cursor == base.len() {
            break;
        }
        // Skip over a removed base inline test span starting at `cursor`.
        if rem_idx < removed.len() && removed[rem_idx].start == cursor {
            cursor = removed[rem_idx].end;
            rem_idx += 1;
            continue;
        }
        // Advance up to the next removal start or insertion point.
        let mut next = base.len();
        if rem_idx < removed.len() && removed[rem_idx].start < next {
            next = removed[rem_idx].start;
        }
        if ins_idx < insert_points.len() && insert_points[ins_idx] < next {
            next = insert_points[ins_idx];
        }
        out.push_str(&base[cursor..next]);
        cursor = next;
    }

    Ok(out)
}

fn strip_spans(src: &str, items: &[InlineItem]) -> String {
    if items.is_empty() {
        return src.to_owned();
    }
    let mut spans: Vec<Range<usize>> = items.iter().map(|i| i.span.clone()).collect();
    spans.sort_by_key(|r| r.start);
    let mut out = String::with_capacity(src.len());
    let mut cursor = 0;
    for r in spans {
        out.push_str(&src[cursor..r.start]);
        cursor = r.end;
    }
    out.push_str(&src[cursor..]);
    out
}

struct Scan {
    items: Vec<InlineItem>,
    mods: Vec<ModBlock>,
}

fn scan_file(src: &str) -> Scan {
    let mut scan = Scan {
        items: Vec::new(),
        mods: Vec::new(),
    };
    let mut scope = Vec::new();
    scan_module_body(src, 0, src.len(), &mut scope, &mut scan);
    scan
}

/// Scan items inside `src[start..end]` (either the file root or inside an
/// inline `mod foo { ... }` body).
fn scan_module_body(src: &str, start: usize, end: usize, scope: &mut Vec<String>, scan: &mut Scan) {
    let bytes = src.as_bytes();
    let mut i = start;

    while i < end {
        i = skip_ws_and_plain_comments(src, i, end);
        if i >= end {
            break;
        }

        // Inner attribute `#![...]` belongs to the enclosing module, never the
        // following item.
        if bytes[i] == b'#' && i + 2 < end && bytes[i + 1] == b'!' && bytes[i + 2] == b'[' {
            i = skip_delimited(src, i + 2, end, b'[', b']');
            continue;
        }

        // Collect contiguous outer attributes (`#[...]`) and outer doc comments
        // (`///`, `/**...*/`) attached to the next item.
        let item_start = i;
        let mut is_test = false;
        loop {
            let j = skip_ws_and_plain_comments(src, i, end);
            if j >= end {
                i = j;
                break;
            }
            if bytes[j] == b'#' && j + 1 < end && bytes[j + 1] == b'[' {
                let close = skip_delimited(src, j + 1, end, b'[', b']');
                if close > j + 2 {
                    let inner = &src[j + 2..close - 1];
                    if is_test_attr(inner) {
                        is_test = true;
                    }
                }
                i = close;
                continue;
            }
            if is_outer_doc_line(bytes, j, end) {
                i = skip_line(bytes, j, end);
                continue;
            }
            if is_outer_doc_block(bytes, j, end) {
                i = skip_block_comment(bytes, j, end);
                continue;
            }
            i = j;
            break;
        }
        if i >= end {
            break;
        }

        // Scan the item header and body at this module's depth until `;` or
        // closing `}` (or `end` on malformed input).
        let header_start = i;
        let mut item_end = end;
        let mut open_brace: Option<usize> = None;
        let mut ended_with_semi = false;

        while i < end {
            let b = bytes[i];
            if b.is_ascii_whitespace() {
                i += 1;
            } else if b == b'/' && i + 1 < end && bytes[i + 1] == b'/' {
                i = skip_line(bytes, i, end);
            } else if b == b'/' && i + 1 < end && bytes[i + 1] == b'*' {
                i = skip_block_comment(bytes, i, end);
            } else if b == b'"' {
                i = skip_string(bytes, i, end);
            } else if b == b'\'' {
                i = skip_char_or_lifetime(src, i, end);
            } else if is_ident_start(b) {
                i = skip_ident_or_prefixed_literal(src, i, end);
            } else if b == b'(' {
                i = skip_delimited(src, i, end, b'(', b')');
            } else if b == b'[' {
                i = skip_delimited(src, i, end, b'[', b']');
            } else if b == b'{' {
                open_brace = Some(i);
                let close = skip_delimited(src, i, end, b'{', b'}');
                item_end = close;
                i = close;
                // A macro invocation like `macro_rules! foo { ... }` or
                // `mod tests { ... }` ends at `}`; a trailing `;` after `}`
                // (e.g. `const X: T = T { ... };`) is handled below.
                break;
            } else if b == b';' {
                ended_with_semi = true;
                item_end = i + 1;
                i += 1;
                break;
            } else {
                i += 1;
            }
        }

        // Handle items where `{ ... }` appears before the terminating `;`:
        // grouped imports (`use crate::{A, B};`) and `const`/`static`/`type`
        // items with `=` before `{`. Excludes `struct S<T = u8> { ... }` and
        // `const fn` items.
        let header_end = open_brace.unwrap_or_else(|| {
            if ended_with_semi {
                item_end.saturating_sub(1)
            } else {
                item_end
            }
        });
        let header = &src[header_start..header_end];
        if open_brace.is_some() && continues_past_brace(header) {
            // Continue scanning to the terminating `;`.
            while i < end {
                let b = bytes[i];
                if b == b';' {
                    ended_with_semi = true;
                    item_end = i + 1;
                    i += 1;
                    break;
                } else if b == b'/' && i + 1 < end && bytes[i + 1] == b'/' {
                    i = skip_line(bytes, i, end);
                } else if b == b'/' && i + 1 < end && bytes[i + 1] == b'*' {
                    i = skip_block_comment(bytes, i, end);
                } else if b == b'"' {
                    i = skip_string(bytes, i, end);
                } else if b == b'\'' {
                    i = skip_char_or_lifetime(src, i, end);
                } else if is_ident_start(b) {
                    i = skip_ident_or_prefixed_literal(src, i, end);
                } else if b == b'(' {
                    i = skip_delimited(src, i, end, b'(', b')');
                } else if b == b'[' {
                    i = skip_delimited(src, i, end, b'[', b']');
                } else if b == b'{' {
                    i = skip_delimited(src, i, end, b'{', b'}');
                } else {
                    i += 1;
                }
            }
        }

        let mod_name = parse_mod_header(header);
        let is_external_mod_decl = ended_with_semi && open_brace.is_none() && mod_name.is_some();

        if is_test && !is_external_mod_decl {
            // Include a single trailing newline if present so stripping leaves
            // clean spacing.
            let span_end = if item_end < end && bytes[item_end] == b'\n' {
                item_end + 1
            } else if item_end + 1 < end && bytes[item_end] == b'\r' && bytes[item_end + 1] == b'\n'
            {
                item_end + 2
            } else {
                item_end
            };
            scan.items.push(InlineItem {
                scope: scope.clone(),
                span: item_start..span_end,
            });
            i = span_end;
        } else if let (Some(name), Some(brace)) = (mod_name, open_brace)
            && !ended_with_semi
            && item_end > brace + 1
        {
            // Recurse into non-test inline `mod <name> { ... }` blocks so
            // nested `#[cfg(test)]` modules are also detected and spliced.
            let close_brace = item_end - 1;
            scope.push(name);
            scan.mods.push(ModBlock {
                scope: scope.clone(),
                close_brace,
            });
            scan_module_body(src, brace + 1, close_brace, scope, scan);
            scope.pop();
        }
    }
}

/// Whether `attr` (the text inside `#[...]`) marks a test-only item:
/// `cfg(test)`, `cfg(all(..., test, ...))`, `test`, or `<path>::test(...)`.
fn is_test_attr(attr: &str) -> bool {
    let tokens = attr_tokens(attr);
    if tokens.is_empty() {
        return false;
    }
    // `#[test]` or `#[path::to::test]` (optionally followed by `(...)`).
    if is_test_path_attr(&tokens) {
        return true;
    }
    // `#[cfg(...)]`
    if tokens.first().map(String::as_str) == Some("cfg")
        && tokens.get(1).map(String::as_str) == Some("(")
        && tokens.last().map(String::as_str) == Some(")")
    {
        return cfg_implies_test(&tokens[2..tokens.len() - 1]);
    }
    // `#[cfg_attr(test, ...)]` or `#[cfg_attr(all(..., test, ...), ...)]`
    if tokens.first().map(String::as_str) == Some("cfg_attr")
        && tokens.get(1).map(String::as_str) == Some("(")
        && tokens.last().map(String::as_str) == Some(")")
    {
        let inner = &tokens[2..tokens.len() - 1];
        if let Some(pred) = split_top_level_commas(inner).first() {
            return cfg_implies_test(pred);
        }
    }
    false
}

fn is_test_path_attr(tokens: &[String]) -> bool {
    // Walk `ident (:: ident)*` optionally followed by `(...)` at end.
    let mut i = 0;
    let mut last_ident: Option<&str> = None;
    while i < tokens.len() {
        if tokens[i] == "::" {
            i += 1;
            continue;
        }
        if is_ident(&tokens[i]) {
            last_ident = Some(&tokens[i]);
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
    if tokens.len() == 1 && tokens[0] == "test" {
        return true;
    }
    if tokens.first().map(String::as_str) == Some("all")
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
        } else if is_ident_start(b) {
            let next = skip_ident_or_prefixed_literal(s, i, end);
            out.push(s[i..next].to_owned());
            i = next;
        } else {
            out.push((b as char).to_string());
            i += 1;
        }
    }
    out
}

/// If `header` is `[pub[(...)]] mod <ident>`, return `<ident>`.
fn parse_mod_header(header: &str) -> Option<String> {
    let tokens = header_words(header);
    let mut i = 0;
    if tokens.get(i).map(String::as_str) == Some("pub") {
        i += 1;
        // `header_words` skips `(...)` groups like `pub(crate)`.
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

fn continues_past_brace(header: &str) -> bool {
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
        } else if is_ident_start(b) {
            i = skip_ident_or_prefixed_literal(header, i, end);
        } else if b == b'(' {
            i = skip_delimited(header, i, end, b'(', b')');
        } else if b == b'[' {
            i = skip_delimited(header, i, end, b'[', b']');
        } else if b == b'=' {
            return true;
        } else {
            i += 1;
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
        } else if is_ident_start(b) {
            let next = skip_ident_or_prefixed_literal(s, i, end);
            out.push(s[i..next].to_owned());
            i = next;
        } else {
            out.push((b as char).to_string());
            i += 1;
        }
    }
    out
}

fn is_ident(s: &str) -> bool {
    let s = s.strip_prefix("r#").unwrap_or(s);
    let mut bytes = s.bytes();
    bytes.next().is_some_and(is_ident_start) && bytes.all(is_ident_continue)
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_outer_doc_line(bytes: &[u8], i: usize, end: usize) -> bool {
    i + 2 < end
        && bytes[i] == b'/'
        && bytes[i + 1] == b'/'
        && bytes[i + 2] == b'/'
        && (i + 3 >= end || bytes[i + 3] != b'/')
}

fn is_outer_doc_block(bytes: &[u8], i: usize, end: usize) -> bool {
    i + 3 < end
        && bytes[i] == b'/'
        && bytes[i + 1] == b'*'
        && bytes[i + 2] == b'*'
        && bytes[i + 3] != b'*'
        && bytes[i + 3] != b'/'
}

/// Skip whitespace and non-outer-doc comments (`//`, `//!`, `/*...*/`, `/*!...*/`).
fn skip_ws_and_plain_comments(src: &str, mut i: usize, end: usize) -> usize {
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

fn skip_line(bytes: &[u8], mut i: usize, end: usize) -> usize {
    while i < end && bytes[i] != b'\n' {
        i += 1;
    }
    if i < end { i + 1 } else { end }
}

fn skip_block_comment(bytes: &[u8], i: usize, end: usize) -> usize {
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

fn skip_string(bytes: &[u8], i: usize, end: usize) -> usize {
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

fn skip_char_or_lifetime(src: &str, i: usize, end: usize) -> usize {
    let bytes = src.as_bytes();
    let mut j = i + 1;
    if j >= end {
        return end;
    }
    if bytes[j] == b'\\' {
        // Escaped char literal (`'\''`, `'\n'`, `'\x7f'`, `'\u{1234}'`).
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
    // Single-character literal (`'a'`, `'é'`) vs lifetime (`'a`, `'static`).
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
    // Lifetime: consume identifier continuation chars.
    while j < end && is_ident_continue(bytes[j]) {
        j += 1;
    }
    j
}

fn skip_ident_or_prefixed_literal(src: &str, i: usize, end: usize) -> usize {
    let bytes = src.as_bytes();
    let mut j = i + 1;
    while j < end && is_ident_continue(bytes[j]) {
        j += 1;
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
    // Raw identifier (`r#type`)
    if word == "r" && j < end && bytes[j] == b'#' {
        j += 1;
        while j < end && is_ident_continue(bytes[j]) {
            j += 1;
        }
    }
    j
}

fn skip_delimited(src: &str, i: usize, end: usize, open: u8, close: u8) -> usize {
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
        } else if is_ident_start(b) {
            j = skip_ident_or_prefixed_literal(src, j, end);
        } else if b == open {
            depth += 1;
            j += 1;
        } else if b == close {
            depth -= 1;
            j += 1;
        } else {
            j += 1;
        }
    }
    j
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splices_head_inline_cfg_test_onto_base_non_test_code() {
        let base = "pub fn f() -> u32 { 1 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn old() { assert_eq!(super::f(), 1); }\n}\n";
        let head = "pub fn f() -> u32 { 2 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn new() { assert_eq!(super::f(), 2); }\n}\n";
        let got = analyze(base, head).unwrap();
        assert!(got.adds_tests);
        assert!(!got.removes_all_tests);
        assert!(got.changes_non_test);
        let spliced = got.spliced.unwrap();
        assert!(spliced.contains("pub fn f() -> u32 { 1 }"));
        assert!(!spliced.contains("pub fn f() -> u32 { 2 }"));
        assert!(spliced.contains("fn new()"));
        assert!(!spliced.contains("fn old()"));
    }

    #[test]
    fn detects_added_inline_cfg_test_when_base_had_none() {
        let base = "pub fn ok() -> bool { false }\n";
        let head = "pub fn ok() -> bool { true }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn catches() { assert!(super::ok()); }\n}\n";
        let got = analyze(base, head).unwrap();
        assert!(got.adds_tests);
        assert!(got.changes_non_test);
        let spliced = got.spliced.unwrap();
        assert!(spliced.contains("pub fn ok() -> bool { false }"));
        assert!(spliced.contains("fn catches()"));
    }

    #[test]
    fn pure_inline_test_edit_marks_changes_non_test_false() {
        let base = "pub fn f() -> u32 { 1 }\n#[cfg(test)]\nmod tests { #[test] fn a() {} }\n";
        let head = "pub fn f() -> u32 { 1 }\n#[cfg(test)]\nmod tests { #[test] fn b() {} }\n";
        let got = analyze(base, head).unwrap();
        assert!(got.adds_tests);
        assert!(!got.changes_non_test);
    }

    #[test]
    fn pure_inline_test_deletion_marks_removes_all_tests_and_does_not_add_tests() {
        let base = "pub fn f() -> u32 { 1 }\n#[cfg(test)]\nmod tests { #[test] fn a() {} }\n";
        let head = "pub fn f() -> u32 { 2 }\n";
        let got = analyze(base, head).unwrap();
        assert!(!got.adds_tests);
        assert!(got.removes_all_tests);
        assert!(got.changes_non_test);
        assert_eq!(got.spliced.as_deref(), Some("pub fn f() -> u32 { 1 }\n"));
    }

    #[test]
    fn external_mod_tests_declaration_is_not_treated_as_inline() {
        let base = "pub fn f() {}\n#[cfg(test)]\nmod tests;\n";
        let head = "pub fn f() {}\n#[cfg(test)]\n#[path = \"other.rs\"]\nmod tests;\n";
        let got = analyze(base, head).unwrap();
        assert!(!got.adds_tests);
        assert!(got.changes_non_test);
        assert!(got.spliced.is_none());
    }

    #[test]
    fn handles_raw_strings_lifetimes_comments_cfg_all_cfg_attr_and_grouped_use() {
        let base = r##"
pub fn f<'a>(s: &'a str) -> &'a str {
    let _ = r#"#[cfg(test)] mod fake { }"#;
    let _ = '\'';
    /* nested /* #[cfg(test)] */ comment */
    s
}
"##;
        let head = r##"
pub fn f<'a>(s: &'a str) -> &'a str {
    let _ = r#"#[cfg(test)] mod fake { }"#;
    let _ = '\'';
    /* nested /* #[cfg(test)] */ comment */
    s.trim()
}

#[cfg(test)]
use std::collections::{HashMap, HashSet};

#[cfg(all(unix, test))]
fn unix_helper() {}

#[cfg_attr(test, test)]
fn attr_test() { assert!(true); }

#[test]
fn standalone_cheat() { assert!(true); }

#[cfg(not(test))]
pub fn prod_only() {}
"##;
        let got = analyze(base, head).unwrap();
        assert!(got.adds_tests);
        assert!(got.changes_non_test);
        let spliced = got.spliced.unwrap();
        assert!(!spliced.contains("s.trim()"));
        assert!(!spliced.contains("pub fn prod_only()"));
        assert!(spliced.contains("use std::collections::{HashMap, HashSet};"));
        assert!(spliced.contains("fn unix_helper()"));
        assert!(spliced.contains("fn attr_test()"));
        assert!(spliced.contains("fn standalone_cheat()"));
    }

    #[test]
    fn splices_nested_inline_cfg_test_including_raw_ident_and_refuses_new_nested_scope() {
        let base = "mod r#match {\n    pub fn f() -> u32 { 1 }\n}\n";
        let head = "mod r#match {\n    pub fn f() -> u32 { 2 }\n    #[cfg(test)]\n    mod t { #[test] fn k() { assert_eq!(super::f(), 2); } }\n}\n";
        let got = analyze(base, head).unwrap();
        assert!(got.adds_tests);
        assert!(got.changes_non_test);
        let spliced = got.spliced.unwrap();
        assert!(spliced.contains("pub fn f() -> u32 { 1 }"));
        assert!(!spliced.contains("pub fn f() -> u32 { 2 }"));
        let mod_end = spliced.rfind('}').unwrap();
        let test_pos = spliced.find("fn k()").unwrap();
        assert!(
            test_pos < mod_end,
            "nested test must stay inside mod r#match"
        );

        // New nested module absent in base must fail closed rather than dumping
        // the inline test at file root.
        let base_no_mod = "pub fn root() {}\n";
        let head_new_mod =
            "pub fn root() {}\nmod fresh {\n    #[cfg(test)]\n    mod t { #[test] fn k() {} }\n}\n";
        let err = analyze(base_no_mod, head_new_mod).unwrap_err();
        assert!(err.contains("new nested module"), "{err}");
    }

    #[test]
    fn default_generic_type_parameter_on_struct_does_not_swallow_following_test_mod() {
        let base = "pub struct Boxed<T = u8> { pub inner: T }\n";
        let head = "pub struct Boxed<T = u16> { pub inner: T }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn check() { let _ = super::Boxed { inner: 1u16 }; }\n}\n";
        let got = analyze(base, head).unwrap();
        assert!(got.adds_tests);
        assert!(got.changes_non_test);
        let spliced = got.spliced.unwrap();
        assert!(spliced.contains("pub struct Boxed<T = u8>"));
        assert!(!spliced.contains("pub struct Boxed<T = u16>"));
        assert!(spliced.contains("fn check()"));
    }
}
