//! Inline Rust `#[cfg(test)]` / `#[test]` AST analyzer and splicer for
//! negative-run planning.
//!
//! Built on `syn::parse_file` + `proc_macro2` byte-range spans so:
//! - Valid Rust syntax (spaced attributes, raw `#[r#test]`, Unicode module
//!   identifiers including `a·b` and combining marks, UTF-8 BOMs, shebangs,
//!   boolean `cfg(true)`) is parsed faithfully and ambiguous constructs fail
//!   closed.
//! - Non-test diffing compares AST production items directly so inserting tests
//!   with blank lines between unchanged production items stays tests-only.
//! - Leaf-level comparison inside retained `#[cfg(test)] mod` blocks preserves
//!   the deletion-only exemption while generating `removed_control` and
//!   `restored_tree` judging pairs for deleted helpers at arbitrary nesting depth.
//! - Files with `macro_rules!`, `#[macro_use]` (direct or via `cfg_attr`),
//!   namespace collisions (including imports and non-ASCII NFC ambiguity), or
//!   changed enclosing/file/item `#[cfg]` fail closed.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use syn::Item;
use syn::spanned::Spanned;

mod attrs;
mod repo;
mod scan;
mod splice;
mod tokens;
mod util;

pub(crate) use repo::RepoScan;
pub(crate) use scan::{
    external_mod_candidate_paths, extract_data_include_paths, extract_external_mods,
    extract_include_paths, file_mentions_macro_or_attr, scan_build_script_file,
};
pub(super) use util::{insert_all_exemptible_names, split_leading_prefix};

use attrs::{
    ItemClass, classify_attrs, collect_file_bindings, collect_token_attr_names,
    collect_unknown_attr_names, enclosing_cfg_signature, has_macro_use_attr,
    macro_def_may_emit_test_attr, macro_invocation_mentions_test, matches_alias, mod_path_attrs,
    path_last_segment, tokens_declare_external_mod, tokens_mention_mod_keyword, unraw,
};
use splice::{
    build_deletion_controls, diff_test_items, splice_scopes, validate_enclosing_and_file_cfg,
    validate_splice_safety,
};
use tokens::collect_macro_callees;
use util::{
    collect_doctest_blocks, collect_macro_body_attr_names, collect_test_mod_inner,
    collect_use_bindings, has_added_or_changed_doctest, is_macro_rules_item, item_byte_range,
    item_key, item_namespaces, mod_header_sig, nested_test_item_error, outer_attrs,
    test_use_bindings,
};

/// Rust item namespaces (value, type, macro) used for accurate production/test
/// collision detection (e.g. `const added` or `use other::added` colliding with
/// `#[test] fn added`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Namespace {
    Value,
    Type,
    Macro,
}

/// An external module declaration (`mod name;`) that was added, declared in a
/// newly added file, or changed its effective `#[cfg]` / `#[path]` attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExternalModChange {
    pub scope: Vec<String>,
    pub ancestor_path_dirs: Vec<Vec<String>>,
    pub name: String,
    pub effective_cfg: Vec<(String, String)>,
    pub path_attrs: Vec<String>,
    pub has_unresolved_path: bool,
    /// True when the external `mod` declaration itself is `#[cfg(test)]`
    /// (`TestOnly`) and will therefore be spliced onto `base`.
    pub is_test_only: bool,
    /// True only when the module already existed in `base` as a single entry at
    /// the same `(scope, name)` with the exact same effective `#[cfg]` and
    /// enclosing `#[path]` directories, and only its own `#[path]` changed.
    pub is_pure_repath: bool,
    /// When `is_pure_repath` is true, the `base` declaration's `#[path]`
    /// attributes so `ci.rs` can verify that the module's OWN previous target
    /// file on `base` was actually deleted in `changes` (preventing an
    /// unrelated test deletion from exempting a newly activated test file).
    pub was_path_attrs: Option<Vec<String>>,
}

/// Result of comparing `base` and `head` versions of a non-test `.rs` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Analysis {
    pub changes_non_test: bool,
    pub adds_tests: bool,
    pub spliced: Option<String>,
    pub removed_control: Option<String>,
    pub restored_tree: Option<String>,
    /// Macro names invoked from `head` that may resolve outside this file
    /// (including invocations appearing before a later local `macro_rules!`
    /// AND unresolved callees of invoked local wrapper macros).
    pub item_macros: BTreeSet<String>,
    /// Unrecognized attribute last-segments on items in `head` (including
    /// inside `#[cfg_attr(...)]`) to verify against cross-file aliases.
    pub unknown_attrs: BTreeSet<String>,
    /// External `mod name;` declarations added or whose effective `#[cfg]` /
    /// `#[path]` changed between `base` and `head`.
    pub changed_external_mods: Vec<ExternalModChange>,
}

/// Result of scanning an added `.rs` file for inline tests, external module
/// declarations, and cross-file macro/attribute references.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddedScan {
    pub has_inline_tests: bool,
    pub item_macros: BTreeSet<String>,
    pub unknown_attrs: BTreeSet<String>,
    pub external_mods: Vec<ExternalModChange>,
}

#[derive(Debug, Clone)]
pub(super) struct TestItem {
    pub(super) scope: Vec<String>,
    pub(super) span: Range<usize>,
    pub(super) text: String,
    pub(super) key: Option<(String, String)>,
    pub(super) namespaces: Vec<(Namespace, String)>,
    pub(super) use_namespaces: Vec<(Namespace, String)>,
    pub(super) has_glob_use: bool,
    pub(super) is_external_mod: bool,
    pub(super) cfg_sig: Vec<(String, String)>,
    pub(super) test_mod: Option<TestModInfo>,
}

#[derive(Debug, Clone)]
pub(super) struct TestModInfo {
    pub(super) header_sig: String,
    pub(super) inner_items: Vec<InnerTestItem>,
    pub(super) mod_close_offsets: BTreeMap<Vec<String>, usize>,
}

#[derive(Debug, Clone)]
pub(super) struct InnerTestItem {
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
    pub(super) path_attrs: (Vec<String>, bool),
}

type CfgSig = Vec<(String, String)>;
type IncludeInv = (Vec<String>, CfgSig, String);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ExternalModDecl {
    pub(super) scope: Vec<String>,
    pub(super) ancestor_path_dirs: Vec<Vec<String>>,
    pub(super) name: String,
    pub(super) effective_cfg: CfgSig,
    pub(super) path_attrs: Vec<String>,
    pub(super) has_unresolved_path: bool,
    pub(super) is_test_only: bool,
}

struct LocalMacroDef {
    name: String,
    direct: bool,
    callees: BTreeSet<String>,
    body_attrs: BTreeSet<String>,
    /// Unconditional local `macro_rules!` names already visible at this macro's
    /// definition point (any other callee could resolve to an imported macro).
    visible_at_def: BTreeSet<String>,
}

pub(super) struct ParsedFile {
    pub(super) file_level_test: bool,
    pub(super) file_cfg_sig: Vec<(String, String)>,
    pub(super) test_items: Vec<TestItem>,
    pub(super) non_test_scopes: BTreeMap<Vec<String>, NonTestScope>,
    pub(super) mod_counts: BTreeMap<(Vec<String>, String), usize>,
    pub(super) external_mods: BTreeSet<ExternalModDecl>,
    pub(super) has_any_macro_rules: bool,
    pub(super) has_macro_use: bool,
    pub(super) prod_namespaces: BTreeSet<(Vec<String>, Namespace, String)>,
    pub(super) non_ascii_prod_scopes: BTreeSet<Vec<String>>,
    pub(super) glob_use_scopes: BTreeSet<Vec<String>>,
    pub(super) non_test_sig: Vec<String>,
    pub(super) ambiguous_items: Vec<(Vec<String>, String, String)>,
    pub(super) suspicious_prod_items: Vec<(Vec<String>, String, String)>,
    /// Local `macro_rules!` definitions with lexical visibility snapshots.
    local_macros: Vec<LocalMacroDef>,
    /// Unqualified macro names resolved outside this file (recorded lexically
    /// at each invocation point + unresolved callees of invoked local macros).
    pub(super) item_macros: BTreeSet<String>,
    /// Invocations that matched a lexically-preceding local `macro_rules!`:
    /// `(scope, name)` so their transitive callees can be checked.
    invoked_local_macros: Vec<(Vec<String>, String)>,
    /// Added/present item-level `include!(...)` invocations `(scope, effective_cfg, text)`.
    include_invocations: Vec<IncludeInv>,
    pub(super) unknown_attrs: BTreeSet<String>,
    doctest_blocks: Vec<String>,
}

/// Scan an added `.rs` file for inline tests, external module declarations,
/// ambiguous conditional test attributes, and cross-file references.
#[cfg(test)]
pub(crate) fn scan_added(src: &str) -> Result<AddedScan, String> {
    scan_added_with_namespaces(src, &BTreeSet::new())
}

pub(crate) fn scan_added_with_namespaces(
    src: &str,
    extra_namespaces: &BTreeSet<String>,
) -> Result<AddedScan, String> {
    let (_, shebang, clean) = split_leading_prefix(src);
    let parsed = parse_and_index(clean, shebang, extra_namespaces)?;
    if !parsed.include_invocations.is_empty() {
        return Err(
            "added file uses item-level `include!(...)` which can pull in tests; move tests into a dedicated test file".into(),
        );
    }
    let has_inline_tests = parsed.file_level_test
        || parsed.test_items.iter().any(|t| !t.is_external_mod)
        || !parsed.ambiguous_items.is_empty();
    if has_inline_tests {
        return Ok(AddedScan {
            has_inline_tests: true,
            item_macros: parsed.item_macros,
            unknown_attrs: parsed.unknown_attrs,
            external_mods: external_mods_list(&parsed.external_mods),
        });
    }
    if let Some((_, _, why)) = parsed.suspicious_prod_items.first() {
        return Err(why.clone());
    }
    if !parsed.doctest_blocks.is_empty() {
        return Err(
            "added Rust file contains doc-comment code blocks (potential doctests) that cannot be verified in a negative tree; move regression tests into a dedicated test file".into(),
        );
    }
    Ok(AddedScan {
        has_inline_tests: false,
        item_macros: parsed.item_macros,
        unknown_attrs: parsed.unknown_attrs,
        external_mods: external_mods_list(&parsed.external_mods),
    })
}

fn external_mods_list(set: &BTreeSet<ExternalModDecl>) -> Vec<ExternalModChange> {
    set.iter()
        .map(|d| ExternalModChange {
            scope: d.scope.clone(),
            ancestor_path_dirs: d.ancestor_path_dirs.clone(),
            name: d.name.clone(),
            effective_cfg: d.effective_cfg.clone(),
            path_attrs: d.path_attrs.clone(),
            has_unresolved_path: d.has_unresolved_path,
            is_test_only: d.is_test_only,
            is_pure_repath: false,
            was_path_attrs: None,
        })
        .collect()
}

/// Analyze `base` and `head` of a modified non-test `.rs` file and splice
/// `head`'s inline test items onto `base`'s non-test code when needed.
#[cfg(test)]
pub(crate) fn analyze(base: &str, head: &str) -> Result<Analysis, String> {
    analyze_with_namespaces(base, head, &BTreeSet::new())
}

pub(crate) fn analyze_with_namespaces(
    base: &str,
    head: &str,
    extra_namespaces: &BTreeSet<String>,
) -> Result<Analysis, String> {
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

    let base_info = parse_and_index(base_clean, base_shebang, extra_namespaces)?;
    let head_info = parse_and_index(head_clean, head_shebang, extra_namespaces)?;

    if base_info.file_level_test || head_info.file_level_test {
        return Err(
            "file-level `#![cfg(test)]` inside a non-test `.rs` path cannot be spliced safely; move tests into a dedicated test file".into(),
        );
    }

    // Refuse added, modified, or cfg-activated item-level `include!(...)`
    // invocations (which can pull in an unchanged test-bearing `.rs` file).
    let base_includes: BTreeSet<&IncludeInv> = base_info.include_invocations.iter().collect();
    for inv in &head_info.include_invocations {
        if !base_includes.contains(inv) {
            return Err(
                "added, modified, or cfg-activated item-level `include!(...)` can activate tests in another file; move tests into a dedicated test file".into(),
            );
        }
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

    if has_added_or_changed_doctest(&base_info.doctest_blocks, &head_info.doctest_blocks) {
        return Err(
            "modified Rust file adds or edits doc-comment code blocks (potential doctests) that cannot be verified in a negative tree; move regression tests into a dedicated test file".into(),
        );
    }
    let changes_non_test = base_info.non_test_sig != head_info.non_test_sig;

    // Collect external `mod name;` declarations that were added or changed
    // their effective `#[cfg]` (including ancestor inline modules' `#[cfg]`!)
    // or `#[path]` attributes (without collapsing duplicate declarations).
    let mut changed_external_mods = Vec::new();
    for decl in &head_info.external_mods {
        if !base_info.external_mods.contains(decl) {
            let base_same: Vec<&ExternalModDecl> = base_info
                .external_mods
                .iter()
                .filter(|b| b.scope == decl.scope && b.name == decl.name)
                .collect();
            let head_same_count = head_info
                .external_mods
                .iter()
                .filter(|h| h.scope == decl.scope && h.name == decl.name)
                .count();
            let is_pure_repath = head_same_count == 1
                && base_same.len() == 1
                && base_same[0].effective_cfg == decl.effective_cfg
                && base_same[0].ancestor_path_dirs == decl.ancestor_path_dirs;
            let was_path_attrs = is_pure_repath.then(|| base_same[0].path_attrs.clone());
            changed_external_mods.push(ExternalModChange {
                scope: decl.scope.clone(),
                ancestor_path_dirs: decl.ancestor_path_dirs.clone(),
                name: decl.name.clone(),
                effective_cfg: decl.effective_cfg.clone(),
                path_attrs: decl.path_attrs.clone(),
                has_unresolved_path: decl.has_unresolved_path,
                is_test_only: decl.is_test_only,
                is_pure_repath,
                was_path_attrs,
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

    let (removed_control, restored_tree) = build_deletion_controls(
        base_clean,
        &spliced_body,
        &base_info,
        &head_info,
        extra_namespaces,
    )?;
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

fn verify_parses(clean: &str, label: &str) -> Result<(), String> {
    syn::parse_file(clean).map_err(|e| {
        format!("reconstructed {label} is not syntactically valid Rust ({e}); move tests into a dedicated test file")
    })?;
    Ok(())
}

pub(super) fn parse_and_index(
    clean: &str,
    shebang: Option<&str>,
    extra_namespaces: &BTreeSet<String>,
) -> Result<ParsedFile, String> {
    let file = syn::parse_file(clean)
        .map_err(|e| format!("failed to parse Rust file for inline test analysis: {e}"))?;

    let mut aliases = BTreeSet::new();
    let mut local_namespaces = BTreeSet::new();
    let has_glob_use = collect_file_bindings(&file, &mut aliases, &mut local_namespaces);
    local_namespaces.extend(extra_namespaces.iter().cloned());
    if has_glob_use {
        // A glob import (`use tools::*;`) can shadow any tool namespace,
        // built-in attribute, derive, or test root.
        insert_all_exemptible_names(&mut local_namespaces);
    }

    let file_level_test = match classify_attrs(&file.attrs, &aliases, &local_namespaces)? {
        ItemClass::Production => false,
        ItemClass::TestOnly { .. } | ItemClass::AmbiguousMixed(_) => true,
    };

    let file_cfg_sig = enclosing_cfg_signature(&file.attrs);
    let mut parsed = ParsedFile {
        file_level_test,
        file_cfg_sig: file_cfg_sig.clone(),
        test_items: Vec::new(),
        non_test_scopes: BTreeMap::new(),
        mod_counts: BTreeMap::new(),
        external_mods: BTreeSet::new(),
        has_any_macro_rules: false,
        has_macro_use: false,
        prod_namespaces: BTreeSet::new(),
        non_ascii_prod_scopes: BTreeSet::new(),
        glob_use_scopes: BTreeSet::new(),
        non_test_sig: Vec::new(),
        ambiguous_items: Vec::new(),
        suspicious_prod_items: Vec::new(),
        local_macros: Vec::new(),
        item_macros: BTreeSet::new(),
        invoked_local_macros: Vec::new(),
        include_invocations: Vec::new(),
        unknown_attrs: BTreeSet::new(),
        doctest_blocks: collect_doctest_blocks(clean, &file),
    };

    if let Some(sb) = shebang {
        parsed.non_test_sig.push(format!("shebang:{sb}"));
    }
    for attr in &file.attrs {
        parsed
            .non_test_sig
            .push(clean[attr.span().byte_range()].trim().to_owned());
    }
    collect_unknown_attr_names(
        &file.attrs,
        &local_namespaces,
        has_glob_use,
        &mut parsed.unknown_attrs,
    );

    let mut scope = Vec::new();
    let mut ancestor_path_dirs = Vec::new();
    let mut ancestor_cfgs = file_cfg_sig;
    let mut visible_local_macros = BTreeSet::new();
    walk_items(
        clean,
        &file.items,
        &aliases,
        &local_namespaces,
        has_glob_use,
        &mut scope,
        &mut ancestor_path_dirs,
        false,
        &mut ancestor_cfgs,
        &mut visible_local_macros,
        &mut parsed,
    )?;

    // Resolve local transitive macro forwarding AND propagate any callee that
    // was NOT already unconditionally defined before the wrapper's definition
    // (e.g. `macro_rules! wrap { () => { make!(added); } }` before a later
    // `macro_rules! make`, or a `#[cfg(any())] macro_rules! make`) into
    // `parsed.item_macros` for `RepoScan`.
    let mut local_test_macros = BTreeSet::new();
    let mut local_defs_by_name: BTreeMap<String, Vec<&LocalMacroDef>> = BTreeMap::new();
    for def in &parsed.local_macros {
        local_defs_by_name
            .entry(def.name.clone())
            .or_default()
            .push(def);
        if def.direct {
            local_test_macros.insert(def.name.clone());
        }
    }
    loop {
        let mut changed = false;
        for def in &parsed.local_macros {
            if !local_test_macros.contains(&def.name)
                && def.callees.iter().any(|c| local_test_macros.contains(c))
            {
                local_test_macros.insert(def.name.clone());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut visited_local = BTreeSet::new();
    let mut queue: Vec<String> = parsed
        .invoked_local_macros
        .iter()
        .map(|(_, n)| n.clone())
        .collect();
    while let Some(name) = queue.pop() {
        if !visited_local.insert(name.clone()) {
            continue;
        }
        if local_test_macros.contains(&name) {
            parsed.suspicious_prod_items.push((
                Vec::new(),
                name.clone(),
                format!("local macro `{name}!` transitively generates `#[test]`/`#[cfg(test)]` or `include!` items; move tests into a dedicated test file"),
            ));
            continue;
        }
        if let Some(defs) = local_defs_by_name.get(&name) {
            for def in defs {
                parsed.unknown_attrs.extend(def.body_attrs.iter().cloned());
                for callee in &def.callees {
                    if local_defs_by_name.contains_key(callee) {
                        queue.push(callee.clone());
                    }
                    if !def.visible_at_def.contains(callee) {
                        parsed.item_macros.insert(callee.clone());
                    }
                }
            }
        }
    }

    Ok(parsed)
}

#[allow(clippy::too_many_arguments)]
fn walk_items(
    clean: &str,
    items: &[Item],
    aliases: &BTreeSet<String>,
    local_namespaces: &BTreeSet<String>,
    has_glob_use: bool,
    scope: &mut Vec<String>,
    ancestor_path_dirs: &mut Vec<Vec<String>>,
    ancestor_unresolved_path: bool,
    ancestor_cfgs: &mut Vec<(String, String)>,
    visible_local_macros: &mut BTreeSet<String>,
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

        // External `mod foo;` declarations (no `{ ... }` inline body): always
        // record in `out.external_mods`, AND if `#[cfg(test)]` (`TestOnly`),
        // ALSO record as a `TestItem` so newly added `#[cfg(test)] mod tests;`
        // gets spliced onto `base` alongside its new test file!
        if let Item::Mod(m) = item
            && m.content.is_none()
        {
            let name = unraw(&m.ident);
            let mut effective_cfg = ancestor_cfgs.clone();
            effective_cfg.extend(enclosing_cfg_signature(&m.attrs));
            let (paths, unresolved) = mod_path_attrs(&m.attrs);
            let class = classify_attrs(&m.attrs, aliases, local_namespaces)?;
            let is_test_only = matches!(class, ItemClass::TestOnly { .. });
            out.external_mods.insert(ExternalModDecl {
                scope: scope.clone(),
                ancestor_path_dirs: ancestor_path_dirs.clone(),
                name: name.clone(),
                effective_cfg,
                path_attrs: paths,
                has_unresolved_path: ancestor_unresolved_path || unresolved,
                is_test_only,
            });
            match class {
                ItemClass::TestOnly { .. } => {
                    out.test_items.push(TestItem {
                        scope: scope.clone(),
                        span,
                        text,
                        key: item_key(item),
                        namespaces: item_namespaces(item),
                        use_namespaces: Vec::new(),
                        has_glob_use: false,
                        is_external_mod: true,
                        cfg_sig: enclosing_cfg_signature(&m.attrs),
                        test_mod: None,
                    });
                }
                ItemClass::AmbiguousMixed(why) => {
                    out.non_test_sig.push(text.clone());
                    out.ambiguous_items.push((scope.clone(), text, why));
                }
                ItemClass::Production => {
                    if !name.is_ascii() {
                        out.non_ascii_prod_scopes.insert(scope.clone());
                    }
                    out.prod_namespaces
                        .insert((scope.clone(), Namespace::Type, name));
                    out.non_test_sig.push(text);
                }
            }
            continue;
        }

        if let Item::Mod(m) = item {
            let name = unraw(&m.ident);
            *out.mod_counts.entry((scope.clone(), name)).or_insert(0) += 1;
        }

        match classify_attrs(item_attrs, aliases, local_namespaces)? {
            ItemClass::TestOnly { .. } => {
                let key = item_key(item);
                let cfg_sig = enclosing_cfg_signature(item_attrs);
                let (use_namespaces, has_glob_use) = match item {
                    Item::Use(u) => test_use_bindings(&u.tree),
                    _ => (Vec::new(), false),
                };
                let test_mod = match item {
                    Item::Mod(m) => {
                        if let Some((brace, inner)) = &m.content {
                            let mod_name = unraw(&m.ident);
                            let (mod_paths, mod_unres) = mod_path_attrs(&m.attrs);
                            let mut seg_opts = vec![mod_name.clone()];
                            for p in mod_paths {
                                if !seg_opts.contains(&p) {
                                    seg_opts.push(p);
                                }
                            }
                            let mut inner_items = Vec::new();
                            let mut mod_close_offsets = BTreeMap::new();
                            mod_close_offsets
                                .insert(Vec::new(), brace.span.close().byte_range().start);
                            let mut sub_path = Vec::new();
                            let mut inner_mod_counts = BTreeMap::new();
                            let prev_cfg_len = ancestor_cfgs.len();
                            ancestor_cfgs.extend(enclosing_cfg_signature(&m.attrs));
                            scope.push(mod_name.clone());
                            ancestor_path_dirs.push(seg_opts);
                            collect_test_mod_inner(
                                clean,
                                inner,
                                scope,
                                ancestor_path_dirs,
                                ancestor_unresolved_path || mod_unres,
                                ancestor_cfgs,
                                &mut sub_path,
                                &mut inner_items,
                                &mut mod_close_offsets,
                                &mut inner_mod_counts,
                                &mut out.has_any_macro_rules,
                                &mut out.external_mods,
                            )?;
                            ancestor_path_dirs.pop();
                            scope.pop();
                            ancestor_cfgs.truncate(prev_cfg_len);
                            for ((parent, name), count) in inner_mod_counts {
                                if count > 1 {
                                    let mut full = scope.clone();
                                    full.push(mod_name.clone());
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
                    use_namespaces,
                    has_glob_use,
                    is_external_mod: false,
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
                    let name = unraw(&m.ident);
                    let (mod_paths, mod_unres) = mod_path_attrs(&m.attrs);
                    let mut seg_opts = vec![name.clone()];
                    for p in mod_paths {
                        if !seg_opts.contains(&p) {
                            seg_opts.push(p);
                        }
                    }
                    let prev_len = ancestor_cfgs.len();
                    ancestor_cfgs.extend(enclosing_cfg_signature(&m.attrs));
                    let mut child_macros = visible_local_macros.clone();
                    scope.push(name);
                    ancestor_path_dirs.push(seg_opts);
                    walk_items(
                        clean,
                        inner,
                        aliases,
                        local_namespaces,
                        has_glob_use,
                        scope,
                        ancestor_path_dirs,
                        ancestor_unresolved_path || mod_unres,
                        ancestor_cfgs,
                        &mut child_macros,
                        out,
                    )?;
                    ancestor_path_dirs.pop();
                    scope.pop();
                    ancestor_cfgs.truncate(prev_len);
                }
            }
            ItemClass::Production => {
                collect_unknown_attr_names(
                    item_attrs,
                    local_namespaces,
                    has_glob_use,
                    &mut out.unknown_attrs,
                );
                if let Item::Use(u) = item {
                    let mut has_glob = false;
                    let mut has_non_ascii = false;
                    collect_use_bindings(
                        &u.tree,
                        scope,
                        &mut out.prod_namespaces,
                        &mut has_glob,
                        &mut has_non_ascii,
                    );
                    if has_glob {
                        out.glob_use_scopes.insert(scope.clone());
                    }
                    if has_non_ascii {
                        out.non_ascii_prod_scopes.insert(scope.clone());
                    }
                }
                for (ns, name) in item_namespaces(item) {
                    if !name.is_ascii() {
                        out.non_ascii_prod_scopes.insert(scope.clone());
                    }
                    out.prod_namespaces.insert((scope.clone(), ns, name));
                }
                if let Item::Verbatim(ts) = item
                    && (macro_def_may_emit_test_attr(ts, aliases)
                        || attrs::tokens_declare_external_mod(ts))
                {
                    out.suspicious_prod_items.push((
                        scope.clone(),
                        text.clone(),
                        "unparsed verbatim item can declare tests or external modules; move tests into a dedicated test file".into(),
                    ));
                }
                if let Item::Macro(mac) = item {
                    if is_macro_rules_item(item) {
                        let direct = macro_def_may_emit_test_attr(&mac.mac.tokens, aliases);
                        if let Some(id) = &mac.ident {
                            let name = unraw(id);
                            let mut callees = BTreeSet::new();
                            collect_macro_callees(&mac.mac.tokens, &mut callees);
                            let mut body_attrs = BTreeSet::new();
                            collect_macro_body_attr_names(
                                &mac.mac.tokens,
                                local_namespaces,
                                has_glob_use,
                                &mut body_attrs,
                            );
                            let unconditional = ancestor_cfgs.is_empty()
                                && enclosing_cfg_signature(item_attrs).is_empty();
                            let visible_at_def = visible_local_macros.clone();
                            if unconditional {
                                visible_local_macros.insert(name.clone());
                            }
                            out.local_macros.push(LocalMacroDef {
                                name,
                                direct,
                                callees,
                                body_attrs,
                                visible_at_def,
                            });
                        }
                        if direct {
                            out.suspicious_prod_items.push((
                                scope.clone(),
                                text.clone(),
                                "non-test `macro_rules!` can generate `#[test]`/`#[cfg(test)]` or `include!` items; move tests into a dedicated test file".into(),
                            ));
                        }
                    } else {
                        let name = path_last_segment(&mac.mac.path);
                        let is_qualified =
                            mac.mac.path.leading_colon.is_some() || mac.mac.path.segments.len() > 1;
                        if name == "include" || matches_alias(&name, aliases) {
                            let mut eff_cfg = ancestor_cfgs.clone();
                            eff_cfg.extend(enclosing_cfg_signature(item_attrs));
                            out.include_invocations
                                .push((scope.clone(), eff_cfg, text.clone()));
                        } else if !is_qualified && visible_local_macros.contains(&name) {
                            out.invoked_local_macros.push((scope.clone(), name));
                        } else {
                            out.item_macros.insert(name);
                        }
                        // Also propagate nested macro callees AND attribute
                        // names inside invocation inputs (e.g.
                        // `items! { #[crate::attrs::case] fn added() {} }`)
                        // and refuse inputs containing external `mod cases;`.
                        collect_token_attr_names(&mac.mac.tokens, &mut out.unknown_attrs);
                        let mut nested_callees = BTreeSet::new();
                        collect_macro_callees(&mac.mac.tokens, &mut nested_callees);
                        for callee in nested_callees {
                            if callee == "include" || matches_alias(&callee, aliases) {
                                let mut eff_cfg = ancestor_cfgs.clone();
                                eff_cfg.extend(enclosing_cfg_signature(item_attrs));
                                out.include_invocations.push((
                                    scope.clone(),
                                    eff_cfg,
                                    text.clone(),
                                ));
                            } else {
                                out.item_macros.insert(callee);
                            }
                        }
                        if tokens_declare_external_mod(&mac.mac.tokens)
                            || tokens_mention_mod_keyword(&mac.mac.tokens)
                        {
                            out.suspicious_prod_items.push((
                                scope.clone(),
                                text.clone(),
                                "item-level macro invocation contains a `mod` declaration/keyword that can activate tests; move tests into a dedicated test file".into(),
                            ));
                        }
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
                    let (mod_paths, mod_unres) = mod_path_attrs(&m.attrs);
                    let mut seg_opts = vec![name.clone()];
                    for p in &mod_paths {
                        if !seg_opts.contains(p) {
                            seg_opts.push(p.clone());
                        }
                    }
                    out.non_test_sig
                        .push(format!("mod_start:{}", mod_header_sig(clean, m)));
                    let mod_cfg = enclosing_cfg_signature(&m.attrs);
                    let prev_len = ancestor_cfgs.len();
                    ancestor_cfgs.extend(mod_cfg.clone());
                    let mut child_macros = visible_local_macros.clone();
                    scope.push(name);
                    ancestor_path_dirs.push(seg_opts);
                    out.non_test_scopes
                        .entry(scope.clone())
                        .or_insert(NonTestScope {
                            close_brace: brace.span.close().byte_range().start,
                            cfg_sig: mod_cfg,
                            path_attrs: (mod_paths, mod_unres),
                        });
                    walk_items(
                        clean,
                        inner,
                        aliases,
                        local_namespaces,
                        has_glob_use,
                        scope,
                        ancestor_path_dirs,
                        ancestor_unresolved_path || mod_unres,
                        ancestor_cfgs,
                        &mut child_macros,
                        out,
                    )?;
                    ancestor_path_dirs.pop();
                    scope.pop();
                    ancestor_cfgs.truncate(prev_len);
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

#[cfg(test)]
mod tests;
