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

use attrs::{
    ItemClass, classify_attrs, collect_suspicious_aliases, enclosing_cfg_signature,
    macro_tokens_contain_test_attr, unraw,
};
use splice::{build_deletion_controls, diff_test_items, splice_scopes, validate_splice_safety};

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
}

#[derive(Debug, Clone)]
pub(super) struct TestItem {
    pub(super) scope: Vec<String>,
    pub(super) span: Range<usize>,
    pub(super) text: String,
    pub(super) key: Option<(String, String)>,
    pub(super) is_macro_rules: bool,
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
    pub(super) span: Range<usize>,
    pub(super) text: String,
    pub(super) is_mod_container: bool,
    pub(super) header_sig: Option<String>,
    pub(super) cfg_sig: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub(super) struct NonTestScope {
    /// Byte offset immediately after any `#![...]` inner attributes inside
    /// this module (or right after `{` when none exist), where restored
    /// `macro_rules!` items are lexically valid.
    pub(super) first_item_start: usize,
    pub(super) close_brace: usize,
    pub(super) cfg_sig: Vec<(String, String)>,
}

pub(super) struct ParsedFile {
    pub(super) file_level_test: bool,
    /// Normalized `#![cfg]` / `#![cfg_attr]` inner attributes at file root.
    pub(super) file_cfg_sig: Vec<(String, String)>,
    /// Byte offset immediately after all `#![...]` file-level inner attributes
    /// (so restoring a deleted `macro_rules!` never lands before `#![...]`).
    pub(super) first_item_start: usize,
    pub(super) test_items: Vec<TestItem>,
    /// Exact byte offsets and normalized `#[cfg]`/`#[cfg_attr]` signature for
    /// each non-test inline `mod` scope.
    pub(super) non_test_scopes: BTreeMap<Vec<String>, NonTestScope>,
    /// Count of ALL inline modules (both non-test and test-only) per
    /// `(parent_scope, unraw_name)` to detect duplicate module declarations.
    pub(super) mod_counts: BTreeMap<(Vec<String>, String), usize>,
    /// Scopes containing at least one production `macro_rules!` definition.
    pub(super) prod_macro_scopes: BTreeSet<Vec<String>>,
    /// Canonical production-only AST signature for exact `changes_non_test`.
    pub(super) non_test_sig: Vec<String>,
    /// Items with `AmbiguousMixed` attributes (`#[cfg_attr(windows, test)]`,
    /// `#[cfg_attr(test, test)]`, etc.), keyed by `(scope, trimmed_text)` with
    /// their error message.
    pub(super) ambiguous_items: Vec<(Vec<String>, String, String)>,
    /// Non-test items containing a macro with `#[test]`/`#[cfg(test)]` or a
    /// nested `#[test]`/`#[cfg(test)]` item inside a `fn`/`const`/`static`/`impl`.
    pub(super) suspicious_prod_items: Vec<(Vec<String>, String, String)>,
}

/// Return true if an added `.rs` file contains any inline tests or ambiguous
/// conditional test attributes; returns `Err` on unparseable Rust or aliased
/// test/cfg attributes so added files fail closed.
pub(crate) fn has_inline_tests(src: &str) -> Result<bool, String> {
    let (_, shebang, clean) = split_leading_prefix(src);
    let parsed = parse_and_index(clean, shebang)?;
    if parsed.file_level_test || !parsed.test_items.is_empty() || !parsed.ambiguous_items.is_empty()
    {
        return Ok(true);
    }
    if let Some((_, _, why)) = parsed.suspicious_prod_items.first() {
        return Err(why.clone());
    }
    Ok(false)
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

    // Refuse if `head` introduces or modifies any `AmbiguousMixed` item
    // (e.g. `#[cfg_attr(windows, test)] pub fn prod()`, `#[p::test]`).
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

    // Never exempt non-test macros containing `#[test]`/`#[cfg(test)]` even if
    // the macro definition itself is unchanged: a new invocation of an
    // unchanged test-generating macro would otherwise escape detection.
    if let Some((_, _, why)) = head_info
        .suspicious_prod_items
        .first()
        .or_else(|| base_info.suspicious_prod_items.first())
    {
        return Err(why.clone());
    }

    let changes_non_test = base_info.non_test_sig != head_info.non_test_sig;

    // Fast path: neither revision has any inline tests.
    if base_info.test_items.is_empty() && head_info.test_items.is_empty() {
        return Ok(Analysis {
            changes_non_test,
            adds_tests: false,
            spliced: None,
            removed_control: None,
            restored_tree: None,
        });
    }

    // Validate enclosing module and file-level `#[cfg]`/`#[cfg_attr]`
    // stability, duplicate scopes, and recursive duplicate test keys BEFORE
    // taking the unchanged-tests fast path (so flipping `#[cfg(windows)]` to
    // `#[cfg(unix)]` on a module containing unchanged tests cannot bypass).
    validate_splice_safety(&base_info, &head_info)?;

    // Determine whether inline tests changed at all, and whether any test was
    // added/modified (as opposed to pure deletion).
    let (tests_changed, adds_tests) = diff_test_items(&base_info.test_items, &head_info.test_items);
    if !tests_changed {
        return Ok(Analysis {
            changes_non_test,
            adds_tests: false,
            spliced: None,
            removed_control: None,
            restored_tree: None,
        });
    }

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
    })
}

/// Split any leading UTF-8 BOM and Rust shebang (`#!` not followed by `[`)
/// before passing source text to `syn::parse_file`, so `syn`'s byte offsets
/// always align 1:1 with `clean`.
fn split_leading_prefix(src: &str) -> (&str, Option<&str>, &str) {
    let without_bom = src.strip_prefix('\u{feff}').unwrap_or(src);
    let bom_len = src.len() - without_bom.len();
    if let Some(after_bang) = without_bom.strip_prefix("#!")
        && !after_bang.trim_start().starts_with('[')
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
    collect_suspicious_aliases(&file, &mut aliases);

    let file_level_test = match classify_attrs(&file.attrs, &aliases)? {
        ItemClass::Production => false,
        ItemClass::TestOnly { .. } | ItemClass::AmbiguousMixed(_) => true,
    };

    let first_item_start = file
        .attrs
        .iter()
        .map(|a| a.span().byte_range().end)
        .max()
        .unwrap_or(0);

    let mut parsed = ParsedFile {
        file_level_test,
        file_cfg_sig: enclosing_cfg_signature(&file.attrs),
        first_item_start,
        test_items: Vec::new(),
        non_test_scopes: BTreeMap::new(),
        mod_counts: BTreeMap::new(),
        prod_macro_scopes: BTreeSet::new(),
        non_test_sig: Vec::new(),
        ambiguous_items: Vec::new(),
        suspicious_prod_items: Vec::new(),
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
    walk_items(clean, &file.items, &aliases, &mut scope, &mut parsed)?;
    Ok(parsed)
}

fn walk_items(
    clean: &str,
    items: &[Item],
    aliases: &BTreeSet<String>,
    scope: &mut Vec<String>,
    out: &mut ParsedFile,
) -> Result<(), String> {
    for item in items {
        let item_attrs = outer_attrs(item);
        let span = item_byte_range(item, item_attrs);
        let text = clean[span.clone()].trim().to_owned();

        // External `mod foo;` declarations (no `{ ... }` inline body) are
        // module pointers whose tests live in separate files handled by `ci.rs`.
        if let Item::Mod(m) = item
            && m.content.is_none()
        {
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

        match classify_attrs(item_attrs, aliases)? {
            ItemClass::TestOnly { .. } => {
                let key = item_key(item);
                let is_macro_rules = is_macro_rules_item(item);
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
                    is_macro_rules,
                    test_mod,
                });
            }
            ItemClass::AmbiguousMixed(why) => {
                out.non_test_sig.push(text.clone());
                out.ambiguous_items.push((scope.clone(), text, why));
                // If an ambiguous item is an inline module, still walk inside
                // so any nested items are inspected.
                if let Item::Mod(m) = item
                    && let Some((_, inner)) = &m.content
                {
                    scope.push(unraw(&m.ident));
                    walk_items(clean, inner, aliases, scope, out)?;
                    scope.pop();
                }
            }
            ItemClass::Production => {
                if is_macro_rules_item(item) {
                    out.prod_macro_scopes.insert(scope.clone());
                }
                if let Item::Macro(mac) = item
                    && macro_tokens_contain_test_attr(&mac.mac.tokens, aliases)
                {
                    out.suspicious_prod_items.push((
                        scope.clone(),
                        text.clone(),
                        "non-test macro references `#[test]`/`#[cfg(test)]`; move tests into a dedicated test file".into(),
                    ));
                }
                if let Item::Mod(m) = item
                    && let Some((brace, inner)) = &m.content
                {
                    let name = unraw(&m.ident);
                    out.non_test_sig
                        .push(format!("mod_start:{}", mod_header_sig(clean, m)));
                    let open_end = brace.span.open().byte_range().end;
                    let first_item_start = m
                        .attrs
                        .iter()
                        .filter(|a| matches!(a.style, syn::AttrStyle::Inner(_)))
                        .map(|a| a.span().byte_range().end)
                        .max()
                        .unwrap_or(open_end)
                        .max(open_end);
                    scope.push(name);
                    out.non_test_scopes
                        .entry(scope.clone())
                        .or_insert(NonTestScope {
                            first_item_start,
                            close_brace: brace.span.close().byte_range().start,
                            cfg_sig: enclosing_cfg_signature(&m.attrs),
                        });
                    walk_items(clean, inner, aliases, scope, out)?;
                    scope.pop();
                    out.non_test_sig.push("mod_end".into());
                } else {
                    if let Some(why) = nested_test_item_error(item, aliases)? {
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
) -> Result<(), String> {
    for item in items {
        let item_attrs = outer_attrs(item);
        let span = item_byte_range(item, item_attrs);
        let text = clean[span.clone()].trim().to_owned();
        let key = item_key(item);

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
            collect_test_mod_inner(clean, inner, sub_path, out, close_offsets, mod_counts)?;
            sub_path.pop();
        } else {
            out.push(InnerTestItem {
                sub_path: sub_path.clone(),
                key,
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
) -> Result<Option<String>, String> {
    struct NestedFinder<'a> {
        root_ptr: *const Item,
        aliases: &'a BTreeSet<String>,
        err: Option<String>,
        found: Option<String>,
    }
    impl<'ast> Visit<'ast> for NestedFinder<'_> {
        fn visit_item(&mut self, item: &'ast Item) {
            if self.err.is_some() || self.found.is_some() {
                return;
            }
            if !std::ptr::eq(item, self.root_ptr) {
                match classify_attrs(outer_attrs(item), self.aliases) {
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
                if let Item::Macro(mac) = item
                    && macro_tokens_contain_test_attr(&mac.mac.tokens, self.aliases)
                {
                    self.found = Some(
                        "nested macro inside a production item references `#[test]`/`#[cfg(test)]`; move tests into a dedicated test file".into(),
                    );
                    return;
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
            ) = classify_attrs(&method.attrs, self.aliases)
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
