//! Inline Rust `#[cfg(test)]` / `#[test]` AST analyzer and splicer for
//! negative-run planning.
//!
//! Built on `syn::parse_file` + `proc_macro2` byte-range spans so:
//! - Valid Rust syntax (spaced attributes, raw `#[r#test]`, Unicode module
//!   identifiers including `a·b` and combining marks, UTF-8 BOMs) is parsed
//!   faithfully, and unparseable/aliased/ambiguous constructs fail closed.
//! - Non-test diffing compares AST production items directly so inserting tests
//!   with blank lines between unchanged production items stays tests-only.
//! - Leaf-level comparison inside retained `#[cfg(test)] mod` blocks preserves
//!   the deletion-only exemption while generating `removed_control` and
//!   `restored_tree` judging pairs for deleted helpers at arbitrary nesting depth.
//! - Order-preserving splicing keeps both existing and newly added
//!   `#[cfg(test)] macro_rules!` definitions above their callers.
//! - Duplicate module scopes (including `mod imp` vs `mod r#imp`), duplicate
//!   test items, and enclosing non-test `#[cfg(...)]` changes fail closed.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, Item};

mod attrs;
mod splice;

pub(crate) use attrs::RepoScan;
use attrs::{
    ItemClass, classify_attrs, collect_file_bindings, collect_macro_callees,
    collect_unknown_attr_names, enclosing_cfg_signature, has_macro_use_attr,
    macro_def_may_emit_test_attr, macro_invocation_mentions_test, mod_path_attr, path_last_segment,
    unraw,
};
use splice::{
    build_deletion_controls, diff_test_items, splice_scopes, validate_enclosing_and_file_cfg,
    validate_splice_safety,
};

/// Rust item namespaces (value, type, macro) used for accurate production/test
/// collision detection (e.g. `const added` colliding with `#[test] fn added`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Namespace {
    Value,
    Type,
    Macro,
}

/// An external module declaration (`mod name;`) that was added or changed its
/// `#[cfg]` / `#[path]` attributes between `base` and `head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExternalModChange {
    pub scope: Vec<String>,
    pub name: String,
    pub path_attr: Option<String>,
}

/// Result of comparing `base` and `head` versions of a non-test `.rs` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Analysis {
    /// True if any non-test (production) code changed between `base` and `head`.
    pub changes_non_test: bool,
    /// True if `head` adds or modifies any inline test item compared to `base`.
    pub adds_tests: bool,
    /// When inline test items changed, `base`'s non-test code with `head`'s
    /// inline test items spliced into matching scopes.
    pub spliced: Option<String>,
    /// When `head` deletes any `base` inline test item (top-level or nested
    /// inside a `#[cfg(test)] mod`), `base` with those deleted items removed
    /// and NO new tests from `head`.
    pub removed_control: Option<String>,
    /// When `removed_control` is set, `spliced` with the deleted `base` items
    /// restored so `removal::judge` can verify whether a failure is caused by
    /// the removal or by `head`'s new tests.
    pub restored_tree: Option<String>,
    /// Unqualified names of non-test item-level macro invocations in `head`
    /// that are NOT satisfied by a local `macro_rules!` in the same file.
    pub item_macros: BTreeSet<String>,
    /// Unrecognized attribute last-segments on items in `head` (including
    /// inside `#[cfg_attr(...)]`) to verify against cross-file aliases.
    pub unknown_attrs: BTreeSet<String>,
    /// External `mod name;` declarations added or whose `#[cfg]`/`#[path]`
    /// changed between `base` and `head`.
    pub changed_external_mods: Vec<ExternalModChange>,
}

/// Result of scanning an added `.rs` file for inline tests and cross-file
/// test-macro / test-attribute references.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddedScan {
    pub has_inline_tests: bool,
    pub item_macros: BTreeSet<String>,
    pub unknown_attrs: BTreeSet<String>,
}

#[derive(Debug, Clone)]
pub(super) struct TestItem {
    pub(super) scope: Vec<String>,
    pub(super) span: Range<usize>,
    pub(super) text: String,
    pub(super) key: Option<(String, String)>,
    pub(super) namespaces: Vec<(Namespace, String)>,
    pub(super) cfg_sig: Vec<(String, String)>,
    /// For `#[cfg(test)] mod name { ... }`: normalized module header (attrs +
    /// visibility + inner attrs) and recursively collected inner items.
    pub(super) test_mod: Option<TestModInfo>,
}

#[derive(Debug, Clone)]
pub(super) struct TestModInfo {
    pub(super) header_sig: String,
    pub(super) inner_items: Vec<InnerTestItem>,
    /// Closing-brace byte offsets of all nested inline modules inside this
    /// test module, keyed by relative module path (e.g. `[]` for this mod,
    /// `["inner"]` for `mod inner { ... }`).
    pub(super) mod_close_offsets: BTreeMap<Vec<String>, usize>,
}

#[derive(Debug, Clone)]
pub(super) struct InnerTestItem {
    /// Path of nested modules inside the top-level `#[cfg(test)] mod`,
    /// e.g. `[]` for direct children, `["inner"]` for `fixtures::inner::helper`.
    pub(super) sub_path: Vec<String>,
    pub(super) key: Option<(String, String)>,
    pub(super) namespaces: Vec<(Namespace, String)>,
    pub(super) span: Range<usize>,
    pub(super) text: String,
    pub(super) is_mod_container: bool,
    pub(super) header_sig: Option<String>,
    pub(super) cfg_sig: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub(super) struct NonTestScope {
    pub(super) close_brace: usize,
    pub(super) cfg_sig: Vec<(String, String)>,
}

type ExternalModValue = (Vec<(String, String)>, Option<String>);

pub(super) struct ParsedFile {
    pub(super) file_level_test: bool,
    /// Normalized `#![cfg]` / `#![cfg_attr]` inner attributes at file root.
    pub(super) file_cfg_sig: Vec<(String, String)>,
    pub(super) test_items: Vec<TestItem>,
    /// Exact byte offsets and normalized `#[cfg]`/`#[cfg_attr]` signature for
    /// each non-test inline `mod` scope.
    pub(super) non_test_scopes: BTreeMap<Vec<String>, NonTestScope>,
    /// Count of ALL inline modules (both non-test and test-only) per
    /// `(parent_scope, unraw_name)` to detect duplicate module declarations.
    pub(super) mod_counts: BTreeMap<(Vec<String>, String), usize>,
    /// External `mod name;` declarations keyed by `(scope, unraw_name)` ->
    /// `(cfg_sig, optional #[path = "..."])`.
    pub(super) external_mods: BTreeMap<(Vec<String>, String), ExternalModValue>,
    /// True if ANY `macro_rules!` definition appears anywhere in the file.
    pub(super) has_any_macro_rules: bool,
    /// True if ANY item in the file carries `#[macro_use]` (which introduces
    /// lexically order-dependent macros from sibling modules or crates).
    pub(super) has_macro_use: bool,
    /// `(scope, Namespace, name)` of every production item in the file, used
    /// to detect cross-kind production/test collisions (e.g. `const` vs `fn`).
    pub(super) prod_namespaces: BTreeSet<(Vec<String>, Namespace, String)>,
    /// Canonical production-only AST signature for exact `changes_non_test`.
    pub(super) non_test_sig: Vec<String>,
    /// Items with `AmbiguousMixed` attributes (`#[cfg_attr(windows, test)]`,
    /// `#[cfg_attr(test, test)]`, etc.), keyed by `(scope, trimmed_text)` with
    /// their error message.
    pub(super) ambiguous_items: Vec<(Vec<String>, String, String)>,
    /// Non-test items containing a test-generating macro or a nested `#[test]`
    /// inside a production `fn`/`const`/`static`/`impl`.
    pub(super) suspicious_prod_items: Vec<(Vec<String>, String, String)>,
    /// Local `macro_rules!` definitions `(name, directly_test_gen, callees)`
    /// for local transitive forwarding checks and shadowing resolution.
    local_macros: Vec<(String, bool, BTreeSet<String>)>,
    /// Unqualified names of non-test item-level macro invocations that may
    /// resolve outside this file (i.e. qualified invocations, or unqualified
    /// invocations not shadowed by a local `macro_rules!` in this file).
    pub(super) item_macros: BTreeSet<String>,
    /// Raw item-level macro invocations `(last_segment, is_qualified)` before
    /// filtering out locally defined non-test macros.
    raw_item_macros: Vec<(String, bool)>,
    /// Unrecognized attribute last-segments on items in this file.
    pub(super) unknown_attrs: BTreeSet<String>,
}

/// Scan an added `.rs` file for inline tests, ambiguous conditional test
/// attributes, and cross-file macro/attribute references.
pub(crate) fn scan_added(src: &str) -> Result<AddedScan, String> {
    let (_, shebang, clean) = split_leading_prefix(src);
    let parsed = parse_and_index(clean, shebang)?;
    if parsed.file_level_test || !parsed.test_items.is_empty() || !parsed.ambiguous_items.is_empty()
    {
        return Ok(AddedScan {
            has_inline_tests: true,
            item_macros: parsed.item_macros,
            unknown_attrs: parsed.unknown_attrs,
        });
    }
    if let Some((_, _, why)) = parsed.suspicious_prod_items.first() {
        return Err(why.clone());
    }
    Ok(AddedScan {
        has_inline_tests: false,
        item_macros: parsed.item_macros,
        unknown_attrs: parsed.unknown_attrs,
    })
}

/// Analyze `base` and `head` of a modified non-test `.rs` file and splice
/// `head`'s inline test items onto `base`'s non-test code when needed.
pub(crate) fn analyze(base: &str, head: &str) -> Result<Analysis, String> {
    if base == head {
        return Ok(Analysis {
            changes_non_test: false,
            adds_tests: false,
            spliced: None,
            removed_control: None,
            restored_tree: None,
            item_macros: BTreeSet::new(),
            unknown_attrs: BTreeSet::new(),
            changed_external_mods: Vec::new(),
        });
    }

    let (base_prefix, base_shebang, base_clean) = split_leading_prefix(base);
    let (_, head_shebang, head_clean) = split_leading_prefix(head);

    let base_info = parse_and_index(base_clean, base_shebang)?;
    let head_info = parse_and_index(head_clean, head_shebang)?;

    if base_info.file_level_test || head_info.file_level_test {
        return Err(
            "file-level `#![cfg(test)]` inside a non-test `.rs` path cannot be spliced safely; move tests into a dedicated test file".into(),
        );
    }

    let base_ambig: BTreeSet<(&[String], &str)> = base_info
        .ambiguous_items
        .iter()
        .map(|(s, t, _)| (s.as_slice(), t.as_str()))
        .collect();
    for (scope, text, why) in &head_info.ambiguous_items {
        if !base_ambig.contains(&(scope.as_slice(), text.as_str())) {
            return Err(why.clone());
        }
    }

    if let Some((_, _, why)) = head_info
        .suspicious_prod_items
        .first()
        .or_else(|| base_info.suspicious_prod_items.first())
    {
        return Err(why.clone());
    }

    let changes_non_test = base_info.non_test_sig != head_info.non_test_sig;

    // Collect external `mod name;` declarations that were added or changed
    // their `#[cfg]`/`#[path]` attributes (e.g. `#[cfg(windows)] mod cases;`
    // flipped to `#[cfg(unix)] mod cases;`).
    let mut changed_external_mods = Vec::new();
    for ((scope, name), val) in &head_info.external_mods {
        if base_info.external_mods.get(&(scope.clone(), name.clone())) != Some(val) {
            changed_external_mods.push(ExternalModChange {
                scope: scope.clone(),
                name: name.clone(),
                path_attr: val.1.clone(),
            });
        }
    }

    if !base_info.test_items.is_empty()
        || !head_info.test_items.is_empty()
        || !base_info.ambiguous_items.is_empty()
        || !head_info.ambiguous_items.is_empty()
    {
        validate_enclosing_and_file_cfg(&base_info, &head_info)?;
    }

    if base_info.test_items.is_empty() && head_info.test_items.is_empty() {
        return Ok(Analysis {
            changes_non_test,
            adds_tests: false,
            spliced: None,
            removed_control: None,
            restored_tree: None,
            item_macros: head_info.item_macros,
            unknown_attrs: head_info.unknown_attrs,
            changed_external_mods,
        });
    }

    let (tests_changed, adds_tests) = diff_test_items(&base_info.test_items, &head_info.test_items);
    if !tests_changed {
        return Ok(Analysis {
            changes_non_test,
            adds_tests: false,
            spliced: None,
            removed_control: None,
            restored_tree: None,
            item_macros: head_info.item_macros,
            unknown_attrs: head_info.unknown_attrs,
            changed_external_mods,
        });
    }

    validate_splice_safety(&base_info, &head_info)?;

    let spliced_body = splice_scopes(base_clean, &base_info, &head_info)?;
    verify_parses(&spliced_body, "spliced negative tree")?;

    let (removed_control, restored_tree) =
        build_deletion_controls(base_clean, &spliced_body, &base_info, &head_info)?;
    if let Some(ctrl) = removed_control.as_deref() {
        verify_parses(ctrl, "removal control tree")?;
    }
    if let Some(rest) = restored_tree.as_deref() {
        verify_parses(rest, "restored control tree")?;
    }

    let wrap_prefix = |s: String| {
        if base_prefix.is_empty() {
            s
        } else {
            format!("{base_prefix}{s}")
        }
    };

    Ok(Analysis {
        changes_non_test,
        adds_tests,
        spliced: Some(wrap_prefix(spliced_body)),
        removed_control: removed_control.map(wrap_prefix),
        restored_tree: restored_tree.map(wrap_prefix),
        item_macros: head_info.item_macros,
        unknown_attrs: head_info.unknown_attrs,
        changed_external_mods,
    })
}

/// Split any leading UTF-8 BOM and valid Rust shebang (`#!` NOT followed by
/// `[` after skipping whitespace and comments, matching `rustc_lexer`) before
/// passing source text to `syn::parse_file`.
pub(super) fn split_leading_prefix(src: &str) -> (&str, Option<&str>, &str) {
    let without_bom = src.strip_prefix('\u{feff}').unwrap_or(src);
    let bom_len = src.len() - without_bom.len();
    if let Some(after_bang) = without_bom.strip_prefix("#!")
        && !skip_ws_and_comments(after_bang).starts_with('[')
    {
        let shebang_end = without_bom
            .find('\n')
            .map(|idx| idx + 1)
            .unwrap_or(without_bom.len());
        let prefix = &src[..bom_len + shebang_end];
        let shebang = &without_bom[..shebang_end];
        let clean = &without_bom[shebang_end..];
        return (prefix, Some(shebang), clean);
    }
    (&src[..bom_len], None, without_bom)
}

/// Exact Rust `Pattern_White_Space` set (`rustc_lexer::is_whitespace`),
/// including bidi marks `U+200E` / `U+200F` that `str::trim_start` misses.
fn is_rust_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{0085}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// Skip Rust `Pattern_White_Space`, `// ...` line comments, and nested
/// `/* ... */` block comments, matching `rustc_lexer::strip_shebang`.
fn skip_ws_and_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start_matches(is_rust_whitespace);
        if let Some(rest) = s.strip_prefix("//") {
            match rest.find('\n') {
                Some(nl) => s = &rest[nl + 1..],
                None => return "",
            }
            continue;
        }
        if let Some(mut rest) = s.strip_prefix("/*") {
            let mut depth = 1usize;
            while depth > 0 && !rest.is_empty() {
                if let Some(r) = rest.strip_prefix("/*") {
                    depth += 1;
                    rest = r;
                } else if let Some(r) = rest.strip_prefix("*/") {
                    depth -= 1;
                    rest = r;
                } else {
                    let ch = rest.chars().next().unwrap();
                    rest = &rest[ch.len_utf8()..];
                }
            }
            s = rest;
            continue;
        }
        return s;
    }
}

fn verify_parses(clean: &str, label: &str) -> Result<(), String> {
    syn::parse_file(clean).map_err(|e| {
        format!("reconstructed {label} is not syntactically valid Rust ({e}); move tests into a dedicated test file")
    })?;
    Ok(())
}

pub(super) fn parse_and_index(clean: &str, shebang: Option<&str>) -> Result<ParsedFile, String> {
    let file = syn::parse_file(clean)
        .map_err(|e| format!("failed to parse Rust file for inline test analysis: {e}"))?;

    let mut aliases = BTreeSet::new();
    let mut local_namespaces = BTreeSet::new();
    collect_file_bindings(&file, &mut aliases, &mut local_namespaces);

    let file_level_test = match classify_attrs(&file.attrs, &aliases, &local_namespaces)? {
        ItemClass::Production => false,
        ItemClass::TestOnly { .. } | ItemClass::AmbiguousMixed(_) => true,
    };

    let mut parsed = ParsedFile {
        file_level_test,
        file_cfg_sig: enclosing_cfg_signature(&file.attrs),
        test_items: Vec::new(),
        non_test_scopes: BTreeMap::new(),
        mod_counts: BTreeMap::new(),
        external_mods: BTreeMap::new(),
        has_any_macro_rules: false,
        has_macro_use: false,
        prod_namespaces: BTreeSet::new(),
        non_test_sig: Vec::new(),
        ambiguous_items: Vec::new(),
        suspicious_prod_items: Vec::new(),
        local_macros: Vec::new(),
        item_macros: BTreeSet::new(),
        raw_item_macros: Vec::new(),
        unknown_attrs: BTreeSet::new(),
    };

    if let Some(sb) = shebang {
        parsed.non_test_sig.push(format!("shebang:{sb}"));
    }
    for attr in &file.attrs {
        parsed
            .non_test_sig
            .push(clean[attr.span().byte_range()].trim().to_owned());
    }

    let mut scope = Vec::new();
    walk_items(
        clean,
        &file.items,
        &aliases,
        &local_namespaces,
        &mut scope,
        &mut parsed,
    )?;

    // Resolve local transitive macro forwarding (e.g. `a!() => b!() => #[test]`)
    // and filter `item_macros` so locally defined non-test macros are not
    // falsely matched against unrelated sibling files.
    let mut local_test_macros = BTreeSet::new();
    let mut local_macro_names = BTreeSet::new();
    for (name, direct, _) in &parsed.local_macros {
        local_macro_names.insert(name.clone());
        if *direct {
            local_test_macros.insert(name.clone());
        }
    }
    loop {
        let mut changed = false;
        for (name, _, callees) in &parsed.local_macros {
            if !local_test_macros.contains(name)
                && callees.iter().any(|c| local_test_macros.contains(c))
            {
                local_test_macros.insert(name.clone());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for (name, is_qualified) in &parsed.raw_item_macros {
        if !is_qualified && local_test_macros.contains(name) {
            parsed.suspicious_prod_items.push((
                Vec::new(),
                name.clone(),
                format!("local macro `{name}!` transitively generates `#[test]`/`#[cfg(test)]` items; move tests into a dedicated test file"),
            ));
        } else if *is_qualified || !local_macro_names.contains(name) {
            parsed.item_macros.insert(name.clone());
        }
    }

    Ok(parsed)
}

fn walk_items(
    clean: &str,
    items: &[Item],
    aliases: &BTreeSet<String>,
    local_namespaces: &BTreeSet<String>,
    scope: &mut Vec<String>,
    out: &mut ParsedFile,
) -> Result<(), String> {
    for item in items {
        let item_attrs = outer_attrs(item);
        let span = item_byte_range(item, item_attrs);
        let text = clean[span.clone()].trim().to_owned();

        if is_macro_rules_item(item) {
            out.has_any_macro_rules = true;
        }
        if has_macro_use_attr(item_attrs) {
            out.has_macro_use = true;
        }

        // External `mod foo;` declarations (no `{ ... }` inline body) are
        // module pointers whose tests live in separate files handled by `ci.rs`,
        // but we record their `(cfg_sig, #[path])` so flipping `#[cfg(windows)]`
        // to `#[cfg(unix)]` on an external test module is still caught.
        if let Item::Mod(m) = item
            && m.content.is_none()
        {
            let name = unraw(&m.ident);
            out.external_mods.insert(
                (scope.clone(), name.clone()),
                (enclosing_cfg_signature(&m.attrs), mod_path_attr(&m.attrs)),
            );
            out.prod_namespaces
                .insert((scope.clone(), Namespace::Type, name));
            out.non_test_sig.push(text);
            continue;
        }

        // Count every inline module (both test-only and non-test) by its
        // canonical unrawed name to catch `mod imp` + `mod r#imp` and duplicate
        // `#[cfg(unix)]`/`#[cfg(windows)]` module pairs.
        if let Item::Mod(m) = item {
            let name = unraw(&m.ident);
            *out.mod_counts.entry((scope.clone(), name)).or_insert(0) += 1;
        }

        match classify_attrs(item_attrs, aliases, local_namespaces)? {
            ItemClass::TestOnly { .. } => {
                let key = item_key(item);
                let cfg_sig = enclosing_cfg_signature(item_attrs);
                let test_mod = match item {
                    Item::Mod(m) => {
                        if let Some((brace, inner)) = &m.content {
                            let mut inner_items = Vec::new();
                            let mut mod_close_offsets = BTreeMap::new();
                            mod_close_offsets
                                .insert(Vec::new(), brace.span.close().byte_range().start);
                            let mut sub_path = Vec::new();
                            let mut inner_mod_counts = BTreeMap::new();
                            collect_test_mod_inner(
                                clean,
                                inner,
                                &mut sub_path,
                                &mut inner_items,
                                &mut mod_close_offsets,
                                &mut inner_mod_counts,
                                &mut out.has_any_macro_rules,
                            )?;
                            for ((parent, name), count) in inner_mod_counts {
                                if count > 1 {
                                    let mut full = scope.clone();
                                    full.push(unraw(&m.ident));
                                    full.extend(parent);
                                    full.push(name);
                                    return Err(format!(
                                        "ambiguous duplicate nested module `{}` inside inline test module; move tests into a dedicated test file",
                                        full.join("::")
                                    ));
                                }
                            }
                            Some(TestModInfo {
                                header_sig: mod_header_sig(clean, m),
                                inner_items,
                                mod_close_offsets,
                            })
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                out.test_items.push(TestItem {
                    scope: scope.clone(),
                    span,
                    text,
                    key,
                    namespaces: item_namespaces(item),
                    cfg_sig,
                    test_mod,
                });
            }
            ItemClass::AmbiguousMixed(why) => {
                out.non_test_sig.push(text.clone());
                out.ambiguous_items.push((scope.clone(), text, why));
                if let Item::Mod(m) = item
                    && let Some((_, inner)) = &m.content
                {
                    scope.push(unraw(&m.ident));
                    walk_items(clean, inner, aliases, local_namespaces, scope, out)?;
                    scope.pop();
                }
            }
            ItemClass::Production => {
                collect_unknown_attr_names(item_attrs, &mut out.unknown_attrs);
                for (ns, name) in item_namespaces(item) {
                    out.prod_namespaces.insert((scope.clone(), ns, name));
                }
                if let Item::Macro(mac) = item {
                    if is_macro_rules_item(item) {
                        let direct = macro_def_may_emit_test_attr(&mac.mac.tokens, aliases);
                        if let Some(id) = &mac.ident {
                            let mut callees = BTreeSet::new();
                            collect_macro_callees(&mac.mac.tokens, &mut callees);
                            out.local_macros.push((unraw(id), direct, callees));
                        }
                        if direct {
                            out.suspicious_prod_items.push((
                                scope.clone(),
                                text.clone(),
                                "non-test `macro_rules!` can generate `#[test]`/`#[cfg(test)]` attributes; move tests into a dedicated test file".into(),
                            ));
                        }
                    } else {
                        let is_qualified =
                            mac.mac.path.leading_colon.is_some() || mac.mac.path.segments.len() > 1;
                        out.raw_item_macros
                            .push((path_last_segment(&mac.mac.path), is_qualified));
                        if macro_invocation_mentions_test(&mac.mac.tokens, aliases) {
                            out.suspicious_prod_items.push((
                                scope.clone(),
                                text.clone(),
                                "non-test item-level macro invocation references `test`; move tests into a dedicated test file".into(),
                            ));
                        }
                    }
                }
                if let Item::Mod(m) = item
                    && let Some((brace, inner)) = &m.content
                {
                    let name = unraw(&m.ident);
                    out.non_test_sig
                        .push(format!("mod_start:{}", mod_header_sig(clean, m)));
                    scope.push(name);
                    out.non_test_scopes
                        .entry(scope.clone())
                        .or_insert(NonTestScope {
                            close_brace: brace.span.close().byte_range().start,
                            cfg_sig: enclosing_cfg_signature(&m.attrs),
                        });
                    walk_items(clean, inner, aliases, local_namespaces, scope, out)?;
                    scope.pop();
                    out.non_test_sig.push("mod_end".into());
                } else {
                    if let Some(why) = nested_test_item_error(item, aliases, local_namespaces)? {
                        out.suspicious_prod_items
                            .push((scope.clone(), text.clone(), why));
                    }
                    out.non_test_sig.push(text);
                }
            }
        }
    }
    Ok(())
}

/// Recursively collect all inner items inside a `#[cfg(test)] mod { ... }`
/// block (at arbitrary nesting depth) for deletion-control tracking and
/// accurate pure-deletion detection.
fn collect_test_mod_inner(
    clean: &str,
    items: &[Item],
    sub_path: &mut Vec<String>,
    out: &mut Vec<InnerTestItem>,
    close_offsets: &mut BTreeMap<Vec<String>, usize>,
    mod_counts: &mut BTreeMap<(Vec<String>, String), usize>,
    has_any_macro_rules: &mut bool,
) -> Result<(), String> {
    for item in items {
        let item_attrs = outer_attrs(item);
        let span = item_byte_range(item, item_attrs);
        let text = clean[span.clone()].trim().to_owned();
        let key = item_key(item);
        if is_macro_rules_item(item) {
            *has_any_macro_rules = true;
        }

        let cfg_sig = enclosing_cfg_signature(item_attrs);
        if let Item::Mod(m) = item
            && let Some((brace, inner)) = &m.content
        {
            let name = unraw(&m.ident);
            *mod_counts
                .entry((sub_path.clone(), name.clone()))
                .or_insert(0) += 1;
            out.push(InnerTestItem {
                sub_path: sub_path.clone(),
                key,
                namespaces: item_namespaces(item),
                span,
                text,
                is_mod_container: true,
                header_sig: Some(mod_header_sig(clean, m)),
                cfg_sig,
            });
            sub_path.push(name);
            close_offsets
                .entry(sub_path.clone())
                .or_insert(brace.span.close().byte_range().start);
            collect_test_mod_inner(
                clean,
                inner,
                sub_path,
                out,
                close_offsets,
                mod_counts,
                has_any_macro_rules,
            )?;
            sub_path.pop();
        } else {
            out.push(InnerTestItem {
                sub_path: sub_path.clone(),
                key,
                namespaces: item_namespaces(item),
                span,
                text,
                is_mod_container: false,
                header_sig: None,
                cfg_sig,
            });
        }
    }
    Ok(())
}

fn outer_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

fn item_byte_range(item: &Item, attrs: &[Attribute]) -> Range<usize> {
    let mut range = item.span().byte_range();
    for attr in attrs {
        let ar = attr.span().byte_range();
        range.start = range.start.min(ar.start);
        range.end = range.end.max(ar.end);
    }
    range
}

fn item_key(item: &Item) -> Option<(String, String)> {
    match item {
        Item::Fn(i) => Some(("fn".into(), unraw(&i.sig.ident))),
        Item::Mod(i) => Some(("mod".into(), unraw(&i.ident))),
        Item::Struct(i) => Some(("struct".into(), unraw(&i.ident))),
        Item::Enum(i) => Some(("enum".into(), unraw(&i.ident))),
        Item::Union(i) => Some(("union".into(), unraw(&i.ident))),
        Item::Trait(i) => Some(("trait".into(), unraw(&i.ident))),
        Item::TraitAlias(i) => Some(("trait".into(), unraw(&i.ident))),
        Item::Type(i) => Some(("type".into(), unraw(&i.ident))),
        Item::Const(i) => Some(("const".into(), unraw(&i.ident))),
        Item::Static(i) => Some(("static".into(), unraw(&i.ident))),
        Item::ExternCrate(i) => Some(("extern_crate".into(), unraw(&i.ident))),
        Item::Macro(i) => {
            if is_macro_rules_item(item) {
                i.ident
                    .as_ref()
                    .map(|id| ("macro_rules!".into(), unraw(id)))
            } else {
                None
            }
        }
        Item::Use(_) | Item::Impl(_) | Item::ForeignMod(_) | _ => None,
    }
}

fn item_namespaces(item: &Item) -> Vec<(Namespace, String)> {
    match item {
        Item::Fn(i) => vec![(Namespace::Value, unraw(&i.sig.ident))],
        Item::Const(i) => vec![(Namespace::Value, unraw(&i.ident))],
        Item::Static(i) => vec![(Namespace::Value, unraw(&i.ident))],
        Item::Struct(i) => {
            let name = unraw(&i.ident);
            if matches!(i.fields, syn::Fields::Unit | syn::Fields::Unnamed(_)) {
                vec![(Namespace::Type, name.clone()), (Namespace::Value, name)]
            } else {
                vec![(Namespace::Type, name)]
            }
        }
        Item::Mod(i) => vec![(Namespace::Type, unraw(&i.ident))],
        Item::Enum(i) => vec![(Namespace::Type, unraw(&i.ident))],
        Item::Union(i) => vec![(Namespace::Type, unraw(&i.ident))],
        Item::Trait(i) => vec![(Namespace::Type, unraw(&i.ident))],
        Item::TraitAlias(i) => vec![(Namespace::Type, unraw(&i.ident))],
        Item::Type(i) => vec![(Namespace::Type, unraw(&i.ident))],
        Item::ExternCrate(i) => vec![(Namespace::Type, unraw(&i.ident))],
        Item::Macro(i) if is_macro_rules_item(item) => i
            .ident
            .as_ref()
            .map(|id| vec![(Namespace::Macro, unraw(id))])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn is_macro_rules_item(item: &Item) -> bool {
    matches!(
        item,
        Item::Macro(m)
            if m.ident.is_some()
                && m.mac.path.is_ident("macro_rules")
    )
}

fn mod_header_sig(clean: &str, m: &syn::ItemMod) -> String {
    let mut parts = Vec::new();
    for attr in &m.attrs {
        parts.push(clean[attr.span().byte_range()].trim().to_owned());
    }
    if !matches!(m.vis, syn::Visibility::Inherited) {
        let vis = clean[m.vis.span().byte_range()].trim();
        if !vis.is_empty() {
            parts.push(vis.to_owned());
        }
    }
    if m.unsafety.is_some() {
        parts.push("unsafe".into());
    }
    parts.push(format!("mod {}", unraw(&m.ident)));
    parts.join(" ")
}

/// Inspect inside a non-test item (such as a production `fn`, `const`,
/// `static`, or `impl`) for nested `#[test]` / `#[cfg(test)]` items (e.g.
/// `fn prod() { #[test] fn sneaky() {} }`) or nested macro invocations carrying
/// test attributes. Ordinary `#[cfg(test)] expr;` statements inside functions
/// remain allowed.
fn nested_test_item_error(
    root: &Item,
    aliases: &BTreeSet<String>,
    local_namespaces: &BTreeSet<String>,
) -> Result<Option<String>, String> {
    struct NestedFinder<'a> {
        root_ptr: *const Item,
        aliases: &'a BTreeSet<String>,
        local_namespaces: &'a BTreeSet<String>,
        err: Option<String>,
        found: Option<String>,
    }
    impl<'ast> Visit<'ast> for NestedFinder<'_> {
        fn visit_item(&mut self, item: &'ast Item) {
            if self.err.is_some() || self.found.is_some() {
                return;
            }
            if !std::ptr::eq(item, self.root_ptr) {
                match classify_attrs(outer_attrs(item), self.aliases, self.local_namespaces) {
                    Ok(ItemClass::TestOnly { .. }) => {
                        self.found = Some(
                            "inline test item nested inside a production function/const/impl cannot be transplanted onto base; move tests to module scope or a dedicated test file".into(),
                        );
                        return;
                    }
                    Ok(ItemClass::AmbiguousMixed(why)) => {
                        self.found = Some(why);
                        return;
                    }
                    Err(e) => {
                        self.err = Some(e);
                        return;
                    }
                    Ok(ItemClass::Production) => {}
                }
                if let Item::Macro(mac) = item {
                    let bad = if is_macro_rules_item(item) {
                        macro_def_may_emit_test_attr(&mac.mac.tokens, self.aliases)
                    } else {
                        macro_invocation_mentions_test(&mac.mac.tokens, self.aliases)
                    };
                    if bad {
                        self.found = Some(
                            "nested macro inside a production item references `#[test]`/`#[cfg(test)]`; move tests into a dedicated test file".into(),
                        );
                        return;
                    }
                }
            }
            visit::visit_item(self, item);
        }

        fn visit_impl_item_fn(&mut self, method: &'ast syn::ImplItemFn) {
            if self.err.is_some() || self.found.is_some() {
                return;
            }
            if let Ok(
                ItemClass::TestOnly {
                    is_test_entry: true,
                }
                | ItemClass::AmbiguousMixed(_),
            ) = classify_attrs(&method.attrs, self.aliases, self.local_namespaces)
            {
                self.found = Some(
                    "test attribute on an impl method cannot be safely spliced; move tests into a dedicated test file".into(),
                );
                return;
            }
            visit::visit_impl_item_fn(self, method);
        }
    }

    let mut finder = NestedFinder {
        root_ptr: root as *const Item,
        aliases,
        local_namespaces,
        err: None,
        found: None,
    };
    finder.visit_item(root);
    if let Some(e) = finder.err {
        return Err(e);
    }
    Ok(finder.found)
}

#[cfg(test)]
mod tests;
