//! Token-aware `.rs` doc-surface analysis for compiler-backed Cargo
//! verification.
//!
//! Extracts doc comments, complete balanced attributes (including multiline
//! `#[doc = ...]`), and non-exempt macro invocations so ordinary production
//! edits beneath untouched doctests (`doconly`, `docprod`) succeed while any
//! change to doc comments, multiline doc attributes, or external doc inputs
//! (`#[doc = include_str!(...)]`) fails closed.
use std::collections::BTreeSet;

/// Summary of the doc-bearing syntax surface of a `.rs` file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct DocSurface {
    /// Verbatim doc comments (`///`, `//!`, `/**`, `/*!`), complete balanced
    /// attributes (`#[...]`, `#![...]`), and non-exempt macro invocations.
    pub items: Vec<String>,
    /// True when any attribute containing `doc`/`cfg_attr` invokes a macro (`!`)
    /// or any non-exempt macro invocation appears in the file (so external
    /// inputs such as `include_str!("../sample.md")` can affect doctests).
    pub has_dynamic_doc: bool,
}

const EXEMPT_STD_EXPR_MACROS: &[&str] = &[
    "vec",
    "format",
    "format_args",
    "print",
    "println",
    "eprint",
    "eprintln",
    "write",
    "writeln",
    "assert",
    "assert_eq",
    "assert_ne",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "panic",
    "todo",
    "unimplemented",
    "unreachable",
    "matches",
    "dbg",
];

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || !b.is_ascii()
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii()
}

/// Skip a Rust char or byte-char literal (`'x'`, `b'x'`, `'\n'`, `'\x22'`,
/// `'\u{22}'`) starting at `i`, without consuming lifetimes such as `'a` or
/// `'static`.
fn skip_rust_char(src: &str, i: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut j = i;
    if j < len && bytes[j] == b'b' {
        j += 1;
    }
    if j >= len || bytes[j] != b'\'' {
        return None;
    }
    j += 1;
    if j >= len {
        return None;
    }
    if bytes[j] == b'\\' {
        j += 1;
        if j >= len {
            return None;
        }
        while j < len && bytes[j] != b'\'' && bytes[j] != b'\n' {
            j += 1;
        }
        if j < len && bytes[j] == b'\'' {
            return Some(j + 1);
        }
        return None;
    }
    let ch = src[j..].chars().next()?;
    let after = j + ch.len_utf8();
    if after < len && bytes[after] == b'\'' {
        Some(after + 1)
    } else {
        None
    }
}

/// Skip a Rust string, byte string, C-string, or raw string starting at `i`
/// (returning the new byte index after the closing delimiter), or `None` if
/// `src[i..]` does not begin a string literal.
fn skip_rust_string(src: &str, i: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut j = i;
    if j < len && matches!(bytes[j], b'b' | b'c') {
        j += 1;
    }
    if j < len && bytes[j] == b'r' {
        j += 1;
        let mut hashes = 0usize;
        while j < len && bytes[j] == b'#' {
            hashes += 1;
            j += 1;
        }
        if j < len && bytes[j] == b'"' {
            j += 1;
            while j < len {
                if bytes[j] == b'"' {
                    let mut h = 0usize;
                    while h < hashes && j + 1 + h < len && bytes[j + 1 + h] == b'#' {
                        h += 1;
                    }
                    if h == hashes {
                        return Some(j + 1 + hashes);
                    }
                }
                j += 1;
            }
            return Some(len);
        }
        return None;
    }
    if j < len && bytes[j] == b'"' {
        j += 1;
        while j < len {
            if bytes[j] == b'\\' && j + 1 < len {
                j += 2;
                continue;
            }
            if bytes[j] == b'"' {
                return Some(j + 1);
            }
            j += 1;
        }
        return Some(len);
    }
    None
}

/// Skip a nested Rust block comment starting at `/*` (`i`), returning the byte
/// index after the matching `*/`.
fn skip_block_comment(src: &str, i: usize) -> usize {
    let bytes = src.as_bytes();
    let mut j = i + 2;
    let mut depth = 1usize;
    while j < bytes.len() && depth > 0 {
        if bytes[j] == b'/' && j + 1 < bytes.len() && bytes[j + 1] == b'*' {
            depth += 1;
            j += 2;
        } else if bytes[j] == b'*' && j + 1 < bytes.len() && bytes[j + 1] == b'/' {
            depth -= 1;
            j += 2;
        } else {
            j += 1;
        }
    }
    j
}

/// Skip a balanced Rust delimited group starting at `(`, `[`, or `{` at `i`,
/// respecting strings, raw strings, char literals, and nested comments.
fn skip_balanced_group(src: &str, i: usize) -> usize {
    let bytes = src.as_bytes();
    let open = bytes[i];
    let close = match open {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        _ => return i + 1,
    };
    let mut j = i + 1;
    let mut depth = 1usize;
    while j < bytes.len() && depth > 0 {
        if let Some(next) = skip_rust_char(src, j) {
            j = next;
            continue;
        }
        if let Some(next) = skip_rust_string(src, j) {
            j = next;
            continue;
        }
        if bytes[j] == b'/' && j + 1 < bytes.len() && bytes[j + 1] == b'/' {
            j = src[j..]
                .find('\n')
                .map(|o| j + o + 1)
                .unwrap_or(bytes.len());
            continue;
        }
        if bytes[j] == b'/' && j + 1 < bytes.len() && bytes[j + 1] == b'*' {
            j = skip_block_comment(src, j);
            continue;
        }
        if bytes[j] == open {
            depth += 1;
        } else if bytes[j] == close {
            depth -= 1;
        }
        j += 1;
    }
    j
}

/// Skip ASCII whitespace and Rust comments (`//...` and nested `/*...*/`)
/// starting at `i`, returning the next non-trivia byte index.
fn skip_ws_and_comments(src: &str, mut i: usize) -> usize {
    let bytes = src.as_bytes();
    let len = bytes.len();
    loop {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i = src[i..].find('\n').map(|o| i + o + 1).unwrap_or(len);
            continue;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i = skip_block_comment(src, i);
            continue;
        }
        return i;
    }
}

/// Token-aware extraction of a `.rs` file's doc-bearing syntax surface:
/// - All doc comments (`///`, `//!`, `/**`, `/*!`), verbatim.
/// - All complete balanced attributes (`#[...]`, `#![...]`), spanning any number
///   of lines, verbatim.
/// - All macro invocations `<path>!(...)` except unshadowed unqualified standard
///   expression macros (`vec!`, `format!`, `assert_eq!`, etc.).
///
/// Also marks `has_dynamic_doc` whenever an attribute containing
/// `doc`/`cfg_attr` invokes a macro (`!`) or any non-exempt macro invocation is
/// present, so external files (e.g. `#[doc = include_str!("../sample.md")]`)
/// cannot escape.
pub(super) fn analyze_rs_doc_surface(src: &str) -> DocSurface {
    let mut surface = DocSurface::default();
    let bytes = src.as_bytes();
    let len = bytes.len();

    // First collect any locally defined `macro_rules! <name>` or `use ...`
    // identifiers that could shadow an exempt std expression macro.
    let mut shadowed_macros: BTreeSet<&str> = BTreeSet::new();
    let mut scan = 0usize;
    while scan < len {
        if let Some(next) = skip_rust_char(src, scan) {
            scan = next;
            continue;
        }
        if let Some(next) = skip_rust_string(src, scan) {
            scan = next;
            continue;
        }
        if bytes[scan] == b'/' && scan + 1 < len && bytes[scan + 1] == b'/' {
            scan = src[scan..].find('\n').map(|o| scan + o + 1).unwrap_or(len);
            continue;
        }
        if bytes[scan] == b'/' && scan + 1 < len && bytes[scan + 1] == b'*' {
            scan = skip_block_comment(src, scan);
            continue;
        }
        if is_ident_start(bytes[scan]) {
            let start = scan;
            while scan < len && is_ident_continue(bytes[scan]) {
                scan += 1;
            }
            let word = &src[start..scan];
            if word == "macro_rules" {
                let mut k = skip_ws_and_comments(src, scan);
                if k < len && bytes[k] == b'!' {
                    k = skip_ws_and_comments(src, k + 1);
                    let ns = k;
                    while k < len && is_ident_continue(bytes[k]) {
                        k += 1;
                    }
                    if k > ns {
                        shadowed_macros.insert(&src[ns..k]);
                    }
                }
            } else if word == "use" {
                let end = src[scan..].find(';').map(|o| scan + o).unwrap_or(len);
                for tok in src[scan..end].split(|c: char| !c.is_alphanumeric() && c != '_') {
                    if EXEMPT_STD_EXPR_MACROS.contains(&tok) {
                        shadowed_macros.insert(tok);
                    }
                }
            }
            continue;
        }
        scan += 1;
    }

    let mut i = 0usize;
    let mut prev_was_colon_colon = false;
    while i < len {
        if let Some(next) = skip_rust_char(src, i) {
            prev_was_colon_colon = false;
            i = next;
            continue;
        }
        if let Some(next) = skip_rust_string(src, i) {
            prev_was_colon_colon = false;
            i = next;
            continue;
        }
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            let line_end = src[i..].find('\n').map(|o| i + o).unwrap_or(len);
            let comment = &src[i..line_end];
            if (comment.starts_with("///") && !comment.starts_with("////"))
                || comment.starts_with("//!")
            {
                surface.items.push(format!("docline:{comment}"));
            }
            i = line_end;
            continue;
        }
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let end = skip_block_comment(src, i);
            let comment = &src[i..end];
            let is_doc =
                (comment.starts_with("/**") && !comment.starts_with("/***") && comment != "/**/")
                    || comment.starts_with("/*!");
            if is_doc {
                surface.items.push(format!("docblock:{comment}"));
            }
            i = end;
            continue;
        }
        if bytes[i] == b'#' {
            let mut k = skip_ws_and_comments(src, i + 1);
            if k < len && bytes[k] == b'!' {
                k = skip_ws_and_comments(src, k + 1);
            }
            if k < len && bytes[k] == b'[' {
                let end = skip_balanced_group(src, k);
                let attr = &src[i..end];
                surface.items.push(format!("attr:{attr}"));
                if (attr.contains("doc") || attr.contains("cfg_attr")) && attr.contains('!') {
                    surface.has_dynamic_doc = true;
                }
                prev_was_colon_colon = false;
                i = end;
                continue;
            }
        }
        if bytes[i] == b':' && i + 1 < len && bytes[i + 1] == b':' {
            prev_was_colon_colon = true;
            i += 2;
            continue;
        }
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if is_ident_start(bytes[i]) {
            let start = i;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            let ident = &src[start..i];
            let qualified = prev_was_colon_colon;
            prev_was_colon_colon = false;

            let k = skip_ws_and_comments(src, i);
            if k < len && bytes[k] == b'!' {
                let mut m = skip_ws_and_comments(src, k + 1);
                // Handle `macro_rules! name { ... }` as well as `<mac>!(...)`.
                if ident == "macro_rules" && m < len && is_ident_start(bytes[m]) {
                    while m < len && is_ident_continue(bytes[m]) {
                        m += 1;
                    }
                    m = skip_ws_and_comments(src, m);
                }
                if m < len && matches!(bytes[m], b'(' | b'[' | b'{') {
                    let end = skip_balanced_group(src, m);
                    let exempt = !qualified
                        && EXEMPT_STD_EXPR_MACROS.contains(&ident)
                        && !shadowed_macros.contains(ident);
                    if !exempt {
                        surface.items.push(format!("macro:{}", &src[start..end]));
                        surface.has_dynamic_doc = true;
                    }
                    i = end;
                    continue;
                }
            }
            continue;
        }
        prev_was_colon_colon = false;
        i += 1;
    }
    surface
}

pub(super) fn rs_doc_surface_unchanged(base_src: &str, head_src: &str) -> bool {
    analyze_rs_doc_surface(base_src).items == analyze_rs_doc_surface(head_src).items
}
