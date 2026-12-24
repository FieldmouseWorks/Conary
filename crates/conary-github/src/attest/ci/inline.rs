//! Inline Rust test extraction for negative-run planning (`docs/ci-attestation.md`).
//!
//! Pure lexical scanning over git blob bytes: no candidate code, macros, or
//! external parsers run. Extracts inline test items (`#[cfg(test)]`,
//! `#[cfg(all(..., test, ...))]`, `#[cfg_attr(..., test)]`, `#[test]`,
//! `#[*::test]`) while leaving external `mod foo;` declarations untouched for
//! `removal.rs`.
//!
//! Unchanged `base` inline items remain in place at their original byte offsets
//! (preserving `macro_rules!` visibility), edited items are replaced in place,
//! and both top-level and inner-module helper deletions emit deletion control
//! trees for `removal.rs`.

use std::collections::HashMap;
use std::ops::Range;

mod lex;
use lex::*;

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
    /// When at least one named `base` inline test item (top-level or inside a
    /// retained `#[cfg(test)] mod`) was removed, `base` with ONLY those removed
    /// items stripped and ZERO new tests—for `removal.rs` deletion control.
    pub(super) removed_control: Option<String>,
    /// Paired with `removed_control`: `spliced` with the removed `base` items
    /// put back beside `head`'s inline tests.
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
    /// For `mod <name> { ... }` test items, the byte range of the inner body
    /// `(open_brace + 1 .. close_brace)` so inner helper deletions can be tracked.
    body_range: Option<Range<usize>>,
}

/// A named item inside a `#[cfg(test)] mod { ... }` body.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InnerItem {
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
/// that did not exist in `base` or is ambiguous due to duplicate modules in
/// either `base` or `head`.
pub(super) fn analyze(base: &str, head: &str) -> Result<Analysis, String> {
    let base_scan = scan_file(base);
    let head_scan = scan_file(head);

    let base_non_test = strip_test_spans_normalized(base, &base_scan.items);
    let head_non_test = strip_test_spans_normalized(head, &head_scan.items);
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

    // Track top-level deleted base inline items AND deleted inner helpers
    // inside retained/modified `#[cfg(test)] mod <name> { ... }` blocks.
    let deleted_top: Vec<&InlineItem> = base_scan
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

    // For each base `mod` test item that is retained & modified in `head`,
    // check whether any named inner item was removed from its body.
    let mut deleted_inner_spans: Vec<Range<usize>> = Vec::new();
    let mut restore_inner_by_head_idx: HashMap<usize, Vec<&str>> = HashMap::new();
    for b in &base_scan.items {
        let (Some(id), Some(b_body)) = (&b.identity, &b.body_range) else {
            continue;
        };
        let matching_heads: Vec<(usize, &InlineItem)> = head_scan
            .items
            .iter()
            .enumerate()
            .filter(|(_, h)| h.scope == b.scope && h.identity.as_ref() == Some(id))
            .collect();
        if matching_heads.len() != 1 {
            continue;
        }
        let (h_idx, h) = matching_heads[0];
        let Some(h_body) = &h.body_range else {
            continue;
        };
        if base[b.span.clone()] == head[h.span.clone()] {
            continue;
        }
        let base_inner = scan_inner_items(base, b_body.start, b_body.end);
        let head_inner = scan_inner_items(head, h_body.start, h_body.end);
        for bi in &base_inner {
            let still_present = match &bi.identity {
                Some(iid) => head_inner
                    .iter()
                    .any(|hi| hi.identity.as_ref() == Some(iid)),
                None => head_inner
                    .iter()
                    .any(|hi| head[hi.span.clone()] == base[bi.span.clone()]),
            };
            if !still_present {
                deleted_inner_spans.push(bi.span.clone());
                restore_inner_by_head_idx
                    .entry(h_idx)
                    .or_default()
                    .push(&base[bi.span.clone()]);
            }
        }
    }

    let spliced = splice(base, &base_scan, head, &head_scan, &[], &HashMap::new())?;
    let (removed_control, restored_tree) =
        if deleted_top.is_empty() && deleted_inner_spans.is_empty() {
            (None, None)
        } else {
            let mut removed_spans: Vec<Range<usize>> =
                deleted_top.iter().map(|i| i.span.clone()).collect();
            removed_spans.extend(deleted_inner_spans);
            let removed_ctrl = strip_ranges(base, &removed_spans);
            let restored = splice(
                base,
                &base_scan,
                head,
                &head_scan,
                &deleted_top,
                &restore_inner_by_head_idx,
            )?;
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

/// Build `base`'s non-test code spliced with `head`'s inline test items while
/// preserving original byte positions of unchanged and in-place-edited items
/// (so `macro_rules!` visibility and item ordering never break).
///
/// Fails closed if any inline test targets a nested module scope that is absent
/// in `base` OR duplicated/ambiguous in either `base` or `head`.
fn splice(
    base: &str,
    base_scan: &Scan,
    head: &str,
    head_scan: &Scan,
    extra_from_base: &[&InlineItem],
    restore_inner_by_head_idx: &HashMap<usize, Vec<&str>>,
) -> Result<String, String> {
    let mut base_scope_counts: HashMap<&[String], usize> = HashMap::new();
    let mut base_scope_close: HashMap<&[String], usize> = HashMap::new();
    for m in &base_scan.mods {
        *base_scope_counts.entry(m.scope.as_slice()).or_default() += 1;
        base_scope_close.insert(m.scope.as_slice(), m.close_brace);
    }
    let mut head_scope_counts: HashMap<&[String], usize> = HashMap::new();
    for m in &head_scan.mods {
        *head_scope_counts.entry(m.scope.as_slice()).or_default() += 1;
    }

    let resolve_pos = |scope: &[String]| -> Result<usize, String> {
        if scope.is_empty() {
            return Ok(base.len());
        }
        let bc = base_scope_counts.get(scope).copied().unwrap_or(0);
        let hc = head_scope_counts.get(scope).copied().unwrap_or(0);
        if bc == 0 {
            return Err(format!(
                "inline test in new nested module `{}` cannot be safely spliced onto base",
                scope.join("::")
            ));
        }
        if bc > 1 || hc > 1 {
            return Err(format!(
                "inline test in ambiguous duplicate nested module `{}` cannot be safely spliced onto base",
                scope.join("::")
            ));
        }
        Ok(base_scope_close[scope])
    };

    // Validate all head inline item scopes up front (even for items that might
    // otherwise match by identity, so duplicate head scopes always fail closed).
    for item in &head_scan.items {
        let _ = resolve_pos(&item.scope)?;
    }

    // Build materialized snippet for each head item (injecting any restored
    // inner helpers right before its closing `}` when building `restored_tree`).
    let head_text = |h_idx: usize, h: &InlineItem| -> String {
        let raw = &head[h.span.clone()];
        let Some(restored) = restore_inner_by_head_idx.get(&h_idx) else {
            return raw.to_owned();
        };
        let Some(body) = &h.body_range else {
            return raw.to_owned();
        };
        let rel_close = body.end - h.span.start;
        let mut out = String::with_capacity(raw.len() + 64);
        out.push_str(&raw[..rel_close]);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        for snippet in restored {
            out.push_str(snippet);
            if !snippet.ends_with('\n') {
                out.push('\n');
            }
        }
        out.push_str(&raw[rel_close..]);
        out
    };

    // Pair base inline items with head inline items in place:
    // 1. Exact text match in same scope -> keep base item untouched in place.
    // 2. Same `(scope, identity)` (unique in base & head) -> replace in place.
    // 3. Unmatched base item -> delete in place (unless listed in `extra_from_base`,
    //    in which case keep it verbatim in place!).
    // 4. Unmatched head item -> append at end of its scope.
    let mut head_used = vec![false; head_scan.items.len()];
    // Span replacements on `base`: `(span, replacement_string)`.
    let mut replacements: Vec<(Range<usize>, String)> = Vec::new();

    for b in &base_scan.items {
        let b_txt = &base[b.span.clone()];
        // If this base item is being explicitly restored in `extra_from_base`,
        // keep it right where it originally lived in `base`.
        if extra_from_base.iter().any(|e| e.span == b.span) {
            continue;
        }
        // Pass 1: exact text match in same scope -> keep in place.
        if let Some((h_idx, _)) = head_scan.items.iter().enumerate().find(|(idx, h)| {
            !head_used[*idx] && h.scope == b.scope && &head[h.span.clone()] == b_txt
        }) {
            head_used[h_idx] = true;
            continue;
        }
        // Pass 2: same `(scope, identity)` -> replace in place.
        if let Some(id) = &b.identity
            && let Some((h_idx, h)) = head_scan.items.iter().enumerate().find(|(idx, h)| {
                !head_used[*idx] && h.scope == b.scope && h.identity.as_ref() == Some(id)
            })
        {
            head_used[h_idx] = true;
            replacements.push((b.span.clone(), head_text(h_idx, h)));
            continue;
        }
        // Otherwise: removed from base in place.
        replacements.push((b.span.clone(), String::new()));
    }

    let mut appends: HashMap<usize, Vec<String>> = HashMap::new();
    for (h_idx, h) in head_scan.items.iter().enumerate() {
        if head_used[h_idx] {
            continue;
        }
        let pos = resolve_pos(&h.scope)?;
        appends.entry(pos).or_default().push(head_text(h_idx, h));
    }

    replacements.sort_by_key(|(r, _)| r.start);
    let mut append_points: Vec<usize> = appends.keys().copied().collect();
    append_points.sort_unstable();

    let mut out = String::with_capacity(base.len() + head.len() / 2);
    let mut cursor = 0usize;
    let mut rep_idx = 0usize;
    let mut app_idx = 0usize;

    while cursor <= base.len() {
        if app_idx < append_points.len() && append_points[app_idx] == cursor {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            for snippet in &appends[&cursor] {
                out.push_str(snippet);
                if !snippet.ends_with('\n') {
                    out.push('\n');
                }
            }
            app_idx += 1;
            continue;
        }
        if cursor == base.len() {
            break;
        }
        if rep_idx < replacements.len() && replacements[rep_idx].0.start == cursor {
            out.push_str(&replacements[rep_idx].1);
            cursor = replacements[rep_idx].0.end;
            rep_idx += 1;
            continue;
        }
        let mut next = base.len();
        if rep_idx < replacements.len() && replacements[rep_idx].0.start < next {
            next = replacements[rep_idx].0.start;
        }
        if app_idx < append_points.len() && append_points[app_idx] < next {
            next = append_points[app_idx];
        }
        out.push_str(&base[cursor..next]);
        cursor = next;
    }

    Ok(out)
}

/// Strip inline test spans AND any blank lines immediately preceding each
/// stripped span so adding `\n\n#[cfg(test)]\nmod tests { ... }` to an
/// otherwise untouched file is recognized as a tests-only change.
fn strip_test_spans_normalized(src: &str, items: &[InlineItem]) -> String {
    if items.is_empty() {
        return src.trim_end_matches(['\r', '\n']).to_owned();
    }
    let bytes = src.as_bytes();
    let mut ranges: Vec<Range<usize>> = Vec::with_capacity(items.len());
    for item in items {
        let mut start = item.span.start;
        while start > 0 {
            // Walk back over horizontal whitespace on the current line.
            let mut line_start = start;
            while line_start > 0 && matches!(bytes[line_start - 1], b' ' | b'\t') {
                line_start -= 1;
            }
            if line_start > 0 && bytes[line_start - 1] == b'\n' {
                let nl = line_start - 1;
                let prev = if nl > 0 && bytes[nl - 1] == b'\r' {
                    nl - 1
                } else {
                    nl
                };
                start = prev;
            } else {
                break;
            }
        }
        ranges.push(start..item.span.end);
    }
    ranges.sort_by_key(|r| r.start);
    // Merge any overlapping normalized ranges.
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for r in ranges {
        if let Some(last) = merged.last_mut()
            && r.start <= last.end
        {
            last.end = last.end.max(r.end);
        } else {
            merged.push(r);
        }
    }
    strip_ranges(src, &merged)
        .trim_end_matches(['\r', '\n'])
        .to_owned()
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
        if r.start < cursor {
            continue;
        }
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

/// Scan top-level items directly inside a `#[cfg(test)] mod { ... }` body to
/// detect partial helper deletions within retained test modules.
fn scan_inner_items(src: &str, start: usize, end: usize) -> Vec<InnerItem> {
    let bytes = src.as_bytes();
    let mut i = start;
    let mut out = Vec::new();
    while i < end {
        i = skip_ws_and_plain_comments(src, i, end);
        if i >= end {
            break;
        }
        if let Some((true, bracket)) = match_attribute_start(src, i, end) {
            i = skip_delimited(src, bracket, end, b'[', b']');
            continue;
        }
        let item_start = i;
        loop {
            let j = skip_ws_and_plain_comments(src, i, end);
            if j >= end {
                i = j;
                break;
            }
            if let Some((false, bracket)) = match_attribute_start(src, j, end) {
                i = skip_delimited(src, bracket, end, b'[', b']');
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
        let (header, item_end, _, _) = scan_item(src, i, end);
        let span_end = include_trailing_newline(bytes, item_end, end);
        out.push(InnerItem {
            identity: parse_item_identity(header),
            span: item_start..span_end,
        });
        i = span_end;
    }
    out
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

        if let Some((true, bracket)) = match_attribute_start(src, i, end) {
            i = skip_delimited(src, bracket, end, b'[', b']');
            continue;
        }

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
                if close > bracket + 1 && is_test_attr(&src[bracket + 1..close - 1]) {
                    is_test = true;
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

        let (header, item_end, open_brace, ended_with_semi) = scan_item(src, i, end);
        let mod_name = parse_mod_header(header);
        let is_external_mod_decl = ended_with_semi && open_brace.is_none() && mod_name.is_some();

        if is_test && !is_external_mod_decl {
            let span_end = include_trailing_newline(bytes, item_end, end);
            let body_range = open_brace
                .filter(|&b| mod_name.is_some() && !ended_with_semi && item_end > b + 1)
                .map(|b| (b + 1)..(item_end - 1));
            scan.items.push(InlineItem {
                scope: scope.clone(),
                identity: parse_item_identity(header),
                span: item_start..span_end,
                body_range,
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
            i = item_end;
        } else {
            i = item_end;
        }
    }
}

fn include_trailing_newline(bytes: &[u8], item_end: usize, end: usize) -> usize {
    if item_end < end && bytes[item_end] == b'\n' {
        item_end + 1
    } else if item_end + 1 < end && bytes[item_end] == b'\r' && bytes[item_end + 1] == b'\n' {
        item_end + 2
    } else {
        item_end
    }
}

/// Scan a single item starting at `header_start` up to its terminating `;` or
/// `}`, returning `(header_slice, item_end, open_brace_offset, ended_with_semi)`.
fn scan_item(src: &str, header_start: usize, end: usize) -> (&str, usize, Option<usize>, bool) {
    let bytes = src.as_bytes();
    let mut i = header_start;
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

    (header, item_end, open_brace, ended_with_semi)
}

#[cfg(test)]
mod tests;
