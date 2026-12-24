//! Inline Rust test extraction for negative-run planning (`docs/ci-attestation.md`).
//!
//! Pure lexical scanning over git blob bytes: no candidate code, macros, or
//! external parsers run. Extracts inline test items (`#[cfg(test)]`,
//! `#[cfg(all(..., test, ...))]`, `#[cfg_attr(test, test)]`, `#[test]`,
//! `#[*::test]`) while leaving external `mod foo;` declarations untouched for
//! `removal.rs`.

use std::collections::HashMap;
use std::ops::Range;

/// What changed in a non-test `.rs` file between `base` and `head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Analysis {
    /// Whether `head` adds or modifies at least one inline test item compared
    /// to `base` (pure deletions and identical items do not count).
    pub(super) adds_tests: bool,
    /// Whether any non-test code in the file changed.
    pub(super) changes_non_test: bool,
    /// When inline test items changed (added, edited, or deleted), the file
    /// formed from `base`'s non-test code spliced with `head`'s inline test
    /// items. `None` when inline tests are unchanged.
    pub(super) spliced: Option<String>,
    /// When at least one named `base` inline test item was removed (even
    /// partially, while other inline tests remained), `base` with ONLY those
    /// removed inline items stripped and ZERO new tests—for `removal.rs`
    /// deletion control.
    pub(super) removed_control: Option<String>,
    /// Paired with `removed_control`: `spliced` with the removed `base` inline
    /// items put back beside `head`'s inline tests.
    pub(super) restored_tree: Option<String>,
}

/// Whether `src` contains at least one inline test item.
pub(super) fn has_inline_tests(src: &str) -> bool {
    !scan_file(src).items.is_empty()
}

/// An inline test item and the inline module path enclosing it (`[]` for file root).
#[derive(Debug, Clone, PartialEq, Eq)]
struct InlineItem {
    scope: Vec<String>,
    identity: Option<(String, String)>,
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
/// that did not exist in `base` or is ambiguous due to duplicate modules.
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
            changes_non_test,
            spliced: None,
            removed_control: None,
            restored_tree: None,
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

    // Track individual base inline items removed without a matching replacement
    // (same scope and `(kind, name)`) in `head`, so partial helper deletions
    // cannot manufacture compile failures on the negative tree.
    let deleted_base: Vec<&InlineItem> = base_scan
        .items
        .iter()
        .filter(|b| match &b.identity {
            Some(id) => !head_scan
                .items
                .iter()
                .any(|h| h.scope == b.scope && h.identity.as_ref() == Some(id)),
            None => !head_scan
                .items
                .iter()
                .any(|h| h.scope == b.scope && head[h.span.clone()] == base[b.span.clone()]),
        })
        .collect();

    let spliced = splice(base, &base_scan, head, &head_scan, &[])?;
    let (removed_control, restored_tree) = if deleted_base.is_empty() {
        (None, None)
    } else {
        let removed_spans: Vec<Range<usize>> =
            deleted_base.iter().map(|i| i.span.clone()).collect();
        let removed_ctrl = strip_ranges(base, &removed_spans);
        let restored = splice(base, &base_scan, head, &head_scan, &deleted_base)?;
        (Some(removed_ctrl), Some(restored))
    };

    Ok(Analysis {
        adds_tests,
        changes_non_test,
        spliced: Some(spliced),
        removed_control,
        restored_tree,
    })
}

/// Build `base`'s non-test code with `head`'s inline test items (plus optional
/// `extra_from_base` restored items) inserted into their matching module
/// scopes. Refuses missing or duplicate/ambiguous nested module scopes.
fn splice(
    base: &str,
    base_scan: &Scan,
    head: &str,
    head_scan: &Scan,
    extra_from_base: &[&InlineItem],
) -> Result<String, String> {
    let mut scope_counts: HashMap<&[String], usize> = HashMap::new();
    let mut scope_close: HashMap<&[String], usize> = HashMap::new();
    for m in &base_scan.mods {
        *scope_counts.entry(m.scope.as_slice()).or_default() += 1;
        scope_close.insert(m.scope.as_slice(), m.close_brace);
    }

    let resolve_pos = |scope: &[String]| -> Result<usize, String> {
        if scope.is_empty() {
            return Ok(base.len());
        }
        match scope_counts.get(scope).copied().unwrap_or(0) {
            0 => Err(format!(
                "inline test in new nested module `{}` cannot be safely spliced onto base",
                scope.join("::")
            )),
            1 => Ok(scope_close[scope]),
            _ => Err(format!(
                "inline test in ambiguous duplicate nested module `{}` cannot be safely spliced onto base",
                scope.join("::")
            )),
        }
    };

    let mut insertions: HashMap<usize, Vec<&str>> = HashMap::new();
    for item in extra_from_base {
        let pos = resolve_pos(&item.scope)?;
        insertions
            .entry(pos)
            .or_default()
            .push(&base[item.span.clone()]);
    }
    for item in &head_scan.items {
        let pos = resolve_pos(&item.scope)?;
        insertions
            .entry(pos)
            .or_default()
            .push(&head[item.span.clone()]);
    }

    let mut removed: Vec<Range<usize>> = base_scan.items.iter().map(|i| i.span.clone()).collect();
    removed.sort_by_key(|r| r.start);

    let mut insert_points: Vec<usize> = insertions.keys().copied().collect();
    insert_points.sort_unstable();

    let mut out = String::with_capacity(base.len() + head.len() / 2);
    let mut cursor = 0usize;
    let mut rem_idx = 0usize;
    let mut ins_idx = 0usize;

    while cursor <= base.len() {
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
        if rem_idx < removed.len() && removed[rem_idx].start == cursor {
            cursor = removed[rem_idx].end;
            rem_idx += 1;
            continue;
        }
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
    let ranges: Vec<Range<usize>> = items.iter().map(|i| i.span.clone()).collect();
    strip_ranges(src, &ranges)
}

fn strip_ranges(src: &str, ranges: &[Range<usize>]) -> String {
    if ranges.is_empty() {
        return src.to_owned();
    }
    let mut spans = ranges.to_vec();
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

/// If `src[i..end]` starts an inner (`#! [ ... ]`) or outer (`# [ ... ]`)
/// attribute (allowing whitespace/comments between `#`, `!`, and `[`), returns
/// `Some((is_inner, open_bracket_offset))`.
fn match_attribute_start(src: &str, i: usize, end: usize) -> Option<(bool, usize)> {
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

        // Inner attribute `#![...]` (including `# ! [...]`) belongs to the
        // enclosing module, never the following item.
        if let Some((true, bracket)) = match_attribute_start(src, i, end) {
            i = skip_delimited(src, bracket, end, b'[', b']');
            continue;
        }

        // Collect contiguous outer attributes (`#[...]` / `# [...]`) and outer
        // doc comments (`///`, `/**...*/`) attached to the next item.
        let item_start = i;
        let mut is_test = false;
        loop {
            let j = skip_ws_and_plain_comments(src, i, end);
            if j >= end {
                i = j;
                break;
            }
            if let Some((false, bracket)) = match_attribute_start(src, j, end) {
                let close = skip_delimited(src, bracket, end, b'[', b']');
                if close > bracket + 1 {
                    let inner = &src[bracket + 1..close - 1];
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
            } else if is_ident_start_at(src, i, end) {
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
                break;
            } else if b == b';' {
                ended_with_semi = true;
                item_end = i + 1;
                i += 1;
                break;
            } else {
                i += next_char_len(src, i, end);
            }
        }

        let header_end = open_brace.unwrap_or_else(|| {
            if ended_with_semi {
                item_end.saturating_sub(1)
            } else {
                item_end
            }
        });
        let header = &src[header_start..header_end];
        if open_brace.is_some() && continues_past_brace(header) {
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
                } else if is_ident_start_at(src, i, end) {
                    i = skip_ident_or_prefixed_literal(src, i, end);
                } else if b == b'(' {
                    i = skip_delimited(src, i, end, b'(', b')');
                } else if b == b'[' {
                    i = skip_delimited(src, i, end, b'[', b']');
                } else if b == b'{' {
                    i = skip_delimited(src, i, end, b'{', b'}');
                } else {
                    i += next_char_len(src, i, end);
                }
            }
        }

        let mod_name = parse_mod_header(header);
        let is_external_mod_decl = ended_with_semi && open_brace.is_none() && mod_name.is_some();

        if is_test && !is_external_mod_decl {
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
                identity: parse_item_identity(header),
                span: item_start..span_end,
            });
            i = span_end;
        } else if let (Some(name), Some(brace)) = (mod_name, open_brace)
            && !ended_with_semi
            && item_end > brace + 1
        {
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

fn strip_raw(tok: &str) -> &str {
    tok.strip_prefix("r#").unwrap_or(tok)
}

/// Whether `attr` (the text inside `#[...]`) marks a test-only item:
/// `cfg(test)`, `cfg(all(..., test, ...))`, `test`, `<path>::test(...)`,
/// or `cfg_attr(P, A...)` where `P` guarantees `test` AND an applied `A` is
/// itself a test-only attribute (so `#[cfg_attr(test, allow(dead_code))]`
/// preserves production functions).
fn is_test_attr(attr: &str) -> bool {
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
        if parts.len() >= 2 && cfg_implies_test(parts[0]) {
            return parts[1..].iter().any(|attr| is_test_attr_tokens(attr));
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
fn parse_mod_header(header: &str) -> Option<String> {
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
/// `struct`, `enum`, `union`, `trait`, `type`) so per-item deletion tracking
/// distinguishes editing an existing item from removing a helper item.
fn parse_item_identity(header: &str) -> Option<(String, String)> {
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

fn is_ident(s: &str) -> bool {
    let s = strip_raw(s);
    let mut chars = s.chars();
    chars.next().is_some_and(is_ident_start_char) && chars.all(is_ident_continue_char)
}

fn is_ident_start_char(c: char) -> bool {
    c == '_' || c.is_alphabetic()
}

fn is_ident_continue_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

fn is_ident_start_at(src: &str, i: usize, end: usize) -> bool {
    src[i..end].chars().next().is_some_and(is_ident_start_char)
}

fn next_char_len(src: &str, i: usize, end: usize) -> usize {
    src[i..end].chars().next().map_or(1, char::len_utf8)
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

/// Skip whitespace and any comments (used inside `# [ ... ]` / `# ! [ ... ]`).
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

fn skip_ident_or_prefixed_literal(src: &str, i: usize, end: usize) -> usize {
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
    // Raw identifier (`r#type`, `r#test`, `r#café`)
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

#[cfg(test)]
mod tests;
