//! Diffing, safety validation, order-preserving splicing, and recursive
//! deletion-control construction for inline Rust negative planning.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use super::{Namespace, ParsedFile, TestItem, TestModInfo, parse_and_index};

/// Compare `base` and `head` test items to decide:
/// - `tests_changed`: whether any inline test item changed/was added/was removed.
/// - `adds_tests`: whether `head` adds or modifies at least one inline test item
///   (pure deletion of an entire test item OR of a leaf test inside a retained
///   `#[cfg(test)] mod` keeps `adds_tests == false`).
pub(super) fn diff_test_items(base: &[TestItem], head: &[TestItem]) -> (bool, bool) {
    let mut base_texts: BTreeMap<(&[String], &str), usize> = BTreeMap::new();
    for b in base {
        *base_texts
            .entry((b.scope.as_slice(), b.text.as_str()))
            .or_insert(0) += 1;
    }
    let mut head_texts: BTreeMap<(&[String], &str), usize> = BTreeMap::new();
    for h in head {
        *head_texts
            .entry((h.scope.as_slice(), h.text.as_str()))
            .or_insert(0) += 1;
    }
    if base_texts == head_texts {
        return (false, false);
    }

    // Index base test modules by `(scope, ("mod", name))` when unique so we can
    // inspect leaf-item changes inside retained `#[cfg(test)] mod` blocks.
    let mut base_mods: BTreeMap<(&[String], &str), Vec<&TestItem>> = BTreeMap::new();
    for b in base {
        if b.test_mod.is_some()
            && let Some((_, name)) = &b.key
        {
            base_mods
                .entry((b.scope.as_slice(), name.as_str()))
                .or_default()
                .push(b);
        }
    }

    let mut remaining_base = base_texts;
    let mut adds_tests = false;

    for h in head {
        let key = (h.scope.as_slice(), h.text.as_str());
        if let Some(count) = remaining_base.get_mut(&key)
            && *count > 0
        {
            *count -= 1;
            continue;
        }

        // If `h` is a modified `#[cfg(test)] mod` matching a unique `base` mod
        // in the same scope, check if `head` only deleted inner items while
        // keeping the module header and all surviving leaf items unchanged.
        if let (Some(h_mod), Some((_, name))) = (&h.test_mod, &h.key)
            && let Some(matches) = base_mods.get(&(h.scope.as_slice(), name.as_str()))
            && matches.len() == 1
            && let Some(b_mod) = &matches[0].test_mod
            && h_mod.header_sig == b_mod.header_sig
            && is_pure_inner_deletion(b_mod, h_mod)
        {
            continue;
        }

        if !h.is_external_mod {
            adds_tests = true;
            break;
        }
    }

    (true, adds_tests)
}

/// Return true if every leaf item in `head_mod` (and every surviving nested
/// module's header) is an unmodified subset of `base_mod`'s leaf items.
fn is_pure_inner_deletion(base_mod: &TestModInfo, head_mod: &TestModInfo) -> bool {
    let mut base_leaves: BTreeMap<(&[String], &str), usize> = BTreeMap::new();
    for item in &base_mod.inner_items {
        if !item.is_mod_container {
            *base_leaves
                .entry((item.sub_path.as_slice(), item.text.as_str()))
                .or_insert(0) += 1;
        }
    }
    for item in &head_mod.inner_items {
        if item.is_mod_container {
            let had_mod = base_mod.inner_items.iter().any(|b| {
                b.is_mod_container
                    && b.sub_path == item.sub_path
                    && b.key == item.key
                    && b.header_sig == item.header_sig
            });
            if !had_mod {
                return false;
            }
            continue;
        }
        let k = (item.sub_path.as_slice(), item.text.as_str());
        match base_leaves.get_mut(&k) {
            Some(c) if *c > 0 => *c -= 1,
            _ => return false,
        }
    }
    true
}

/// Validate file-level and enclosing non-test module `#[cfg]`/`#[cfg_attr]`
/// stability (and duplicate scopes) for every scope containing inline tests OR
/// ambiguous conditional test items, BEFORE taking any unchanged-tests fast path.
pub(super) fn validate_enclosing_and_file_cfg(
    base: &ParsedFile,
    head: &ParsedFile,
) -> Result<(), String> {
    if base.file_cfg_sig != head.file_cfg_sig {
        return Err(
            "file-level `#![cfg]`/`#![cfg_attr]` attributes changed between base and head; cannot safely transplant inline tests".into(),
        );
    }

    let mut touched_scopes: BTreeSet<&Vec<String>> = BTreeSet::new();
    for item in base.test_items.iter().chain(&head.test_items) {
        touched_scopes.insert(&item.scope);
    }
    for (scope, _, _) in base.ambiguous_items.iter().chain(&head.ambiguous_items) {
        touched_scopes.insert(scope);
    }

    for scope in &touched_scopes {
        if scope.is_empty() {
            continue;
        }
        if !base.non_test_scopes.contains_key(*scope) {
            return Err(format!(
                "inline tests inside new nested module `{}` cannot be safely transplanted onto base; move tests into a dedicated test file or an existing module",
                scope.join("::")
            ));
        }
        for depth in 1..=scope.len() {
            let parent = scope[..depth - 1].to_vec();
            let name = scope[depth - 1].clone();
            let base_count = base
                .mod_counts
                .get(&(parent.clone(), name.clone()))
                .copied()
                .unwrap_or(0);
            let head_count = head.mod_counts.get(&(parent, name)).copied().unwrap_or(0);
            if base_count > 1 || head_count > 1 {
                return Err(format!(
                    "ambiguous duplicate nested module `{}` in file; move tests into a dedicated test file",
                    scope[..depth].join("::")
                ));
            }
            let prefix = scope[..depth].to_vec();
            let base_cfg = base.non_test_scopes.get(&prefix).map(|s| &s.cfg_sig);
            let head_cfg = head.non_test_scopes.get(&prefix).map(|s| &s.cfg_sig);
            if base_cfg != head_cfg {
                return Err(format!(
                    "enclosing module `{}` changed its #[cfg]/#[cfg_attr] attributes between base and head; cannot safely transplant inline tests",
                    prefix.join("::")
                ));
            }
            let base_path = base.non_test_scopes.get(&prefix).map(|s| &s.path_attrs);
            let head_path = head.non_test_scopes.get(&prefix).map(|s| &s.path_attrs);
            if base_path != head_path {
                return Err(format!(
                    "enclosing module `{}` changed its #[path] attributes between base and head; cannot safely transplant inline tests",
                    prefix.join("::")
                ));
            }
        }
    }

    Ok(())
}

/// Refuse any splice that can alter lexical macro resolution, silently disable
/// a retained helper via `#[cfg]` changes, collide with a base production item,
/// or match ambiguous duplicate keys (top-level or inside `#[cfg(test)] mod`).
pub(super) fn validate_splice_safety(base: &ParsedFile, head: &ParsedFile) -> Result<(), String> {
    validate_enclosing_and_file_cfg(base, head)?;

    // Refuse splicing whenever the file defines ANY `macro_rules!` OR carries
    // `#[macro_use]` (which introduces lexically order-dependent macros from
    // sibling modules or crates) alongside modified inline tests.
    if base.has_any_macro_rules
        || head.has_any_macro_rules
        || base.has_macro_use
        || head.has_macro_use
    {
        return Err(
            "file defines `macro_rules!` or uses `#[macro_use]` alongside modified inline tests; move tests into a dedicated test file so macro lexical scoping is preserved".into(),
        );
    }

    // Refuse duplicate names within the same Rust namespace (top-level AND
    // recursively inside `#[cfg(test)] mod` blocks) in either base or head.
    for (side, info) in [("base", base), ("head", head)] {
        let mut seen_ns: BTreeSet<(&[String], Namespace, &str)> = BTreeSet::new();
        for item in &info.test_items {
            for (ns, name) in &item.namespaces {
                if !seen_ns.insert((item.scope.as_slice(), *ns, name.as_str())) {
                    return Err(format!(
                        "ambiguous duplicate inline test item `{name}` in {side}; move conditional test items into dedicated test files"
                    ));
                }
            }
            if let (Some(tmod), Some((_, mod_name))) = (&item.test_mod, &item.key) {
                let mut seen_inner: BTreeSet<(&[String], Namespace, &str)> = BTreeSet::new();
                for inner in &tmod.inner_items {
                    for (ns, name) in &inner.namespaces {
                        if !seen_inner.insert((inner.sub_path.as_slice(), *ns, name.as_str())) {
                            return Err(format!(
                                "ambiguous duplicate item `{name}` inside inline test module `{mod_name}` in {side}; move conditional helpers into a dedicated test file"
                            ));
                        }
                    }
                }
            }
        }
    }

    // Refuse if ANY head test item collides in Rust's `(scope, Namespace, name)`
    // with a `base` production item or import (e.g. `const added`, `use other::added`),
    // if the scope has a production glob import (`use other::*;`), or if a
    // non-ASCII test identifier is spliced into a scope with non-ASCII
    // production identifiers (preventing Unicode NFC collisions like `café` vs
    // `cafe\u{301}`).
    for h in &head.test_items {
        if base.glob_use_scopes.contains(&h.scope) || h.has_glob_use {
            return Err(
                "cannot safely splice inline tests into a scope containing a glob import (`use ...::*;`); move tests into a dedicated test file".into(),
            );
        }
        for (ns, name) in h.namespaces.iter().chain(&h.use_namespaces) {
            if !name.is_ascii() && base.non_ascii_prod_scopes.contains(&h.scope) {
                return Err(format!(
                    "non-ASCII inline test identifier `{name}` in a scope with non-ASCII production identifiers cannot be safely spliced without NFC collision risk; move tests into a dedicated test file"
                ));
            }
            if base
                .prod_namespaces
                .contains(&(h.scope.clone(), *ns, name.clone()))
            {
                return Err(format!(
                    "inline test item `{name}` collides in Rust's {ns:?} namespace with an existing base production item or import; move tests into a dedicated test file"
                ));
            }
        }
    }

    // Refuse if ANY retained top-level test item OR inner item inside a
    // retained `#[cfg(test)] mod` changed its `#[cfg]`/`#[cfg_attr]` attributes
    // (e.g. `#[cfg(test)] fn helper` -> `#[cfg(all(test, windows))] fn helper`
    // disabling a helper on Linux without removing its key).
    for b in &base.test_items {
        if let Some((kind, name)) = &b.key
            && let Some(h) = head.test_items.iter().find(|h| {
                h.scope == b.scope && h.key.as_ref() == Some(&(kind.clone(), name.clone()))
            })
            && b.cfg_sig != h.cfg_sig
        {
            return Err(format!(
                "inline test {kind} `{name}` changed its #[cfg]/#[cfg_attr] attributes between base and head; move tests into a dedicated test file"
            ));
        }

        let (Some(b_mod), Some((_, mod_name))) = (&b.test_mod, &b.key) else {
            continue;
        };
        let Some(h_mod) = head
            .test_items
            .iter()
            .find(|h| {
                h.scope == b.scope
                    && h.test_mod.is_some()
                    && h.key.as_ref().map(|(_, n)| n.as_str()) == Some(mod_name.as_str())
            })
            .and_then(|h| h.test_mod.as_ref())
        else {
            continue;
        };
        for bi in &b_mod.inner_items {
            let Some((kind, name)) = &bi.key else {
                continue;
            };
            if let Some(hi) = h_mod.inner_items.iter().find(|hi| {
                hi.sub_path == bi.sub_path && hi.key.as_ref() == Some(&(kind.clone(), name.clone()))
            }) && bi.cfg_sig != hi.cfg_sig
            {
                return Err(format!(
                    "inner {kind} `{name}` inside inline test module `{mod_name}` changed its #[cfg]/#[cfg_attr] attributes; move tests into a dedicated test file"
                ));
            }
        }
    }

    Ok(())
}

/// Splice `head`'s inline test items into `base` preserving both existing
/// anchor positions AND `head`'s declaration order (so newly added
/// `#[cfg(test)] macro_rules!` items stay above their callers).
pub(super) fn splice_scopes(
    base_clean: &str,
    base_info: &ParsedFile,
    head_info: &ParsedFile,
) -> Result<String, String> {
    let mut base_by_scope: BTreeMap<&[String], Vec<&TestItem>> = BTreeMap::new();
    for b in &base_info.test_items {
        base_by_scope.entry(b.scope.as_slice()).or_default().push(b);
    }
    let mut head_by_scope: BTreeMap<&[String], Vec<&TestItem>> = BTreeMap::new();
    for h in &head_info.test_items {
        head_by_scope.entry(h.scope.as_slice()).or_default().push(h);
    }

    let mut all_scopes: BTreeSet<&[String]> = BTreeSet::new();
    all_scopes.extend(base_by_scope.keys().copied());
    all_scopes.extend(head_by_scope.keys().copied());

    let mut edits: Vec<(usize, usize, String)> = Vec::new();

    for scope in all_scopes {
        let b_items = base_by_scope.get(scope).map(Vec::as_slice).unwrap_or(&[]);
        let h_items = head_by_scope.get(scope).map(Vec::as_slice).unwrap_or(&[]);

        let mut used_base = vec![false; b_items.len()];
        let mut anchor_for_head: Vec<Option<usize>> = vec![None; h_items.len()];

        for (hi, h) in h_items.iter().enumerate() {
            if let Some(hk) = &h.key {
                if let Some((bi, _)) = b_items
                    .iter()
                    .enumerate()
                    .find(|(bi, b)| !used_base[*bi] && b.key.as_ref() == Some(hk))
                {
                    used_base[bi] = true;
                    anchor_for_head[hi] = Some(bi);
                }
            } else if let Some((bi, _)) = b_items
                .iter()
                .enumerate()
                .find(|(bi, b)| !used_base[*bi] && b.key.is_none() && b.text == h.text)
            {
                used_base[bi] = true;
                anchor_for_head[hi] = Some(bi);
            }
        }

        // Enforce monotonicity on anchored items so reordering a `macro_rules!`
        // before an earlier anchored caller never places it after its caller.
        let mut min_next_base = usize::MAX;
        for hi in (0..h_items.len()).rev() {
            if let Some(bi) = anchor_for_head[hi] {
                if bi < min_next_base {
                    min_next_base = bi;
                } else {
                    anchor_for_head[hi] = None;
                }
            }
        }

        let mut before_base: BTreeMap<usize, Vec<&str>> = BTreeMap::new();
        let mut replace_base: BTreeMap<usize, &str> = BTreeMap::new();
        let mut append_end: Vec<&str> = Vec::new();

        let mut next_anchor: Option<usize> = None;
        for hi in (0..h_items.len()).rev() {
            if let Some(bi) = anchor_for_head[hi] {
                replace_base.insert(bi, h_items[hi].text.as_str());
                next_anchor = Some(bi);
            } else if let Some(bi) = next_anchor {
                before_base
                    .entry(bi)
                    .or_default()
                    .push(h_items[hi].text.as_str());
            } else {
                append_end.push(h_items[hi].text.as_str());
            }
        }
        for list in before_base.values_mut() {
            list.reverse();
        }
        append_end.reverse();

        for (bi, b) in b_items.iter().enumerate() {
            let mut replacement = String::new();
            if let Some(prefixes) = before_base.get(&bi) {
                for p in prefixes {
                    replacement.push_str(p);
                    replacement.push_str("\n\n");
                }
            }
            if let Some(body) = replace_base.get(&bi) {
                replacement.push_str(body);
            }
            edits.push((b.span.start, b.span.end, replacement));
        }

        if !append_end.is_empty() {
            let insert_at = if scope.is_empty() {
                base_clean.len()
            } else {
                base_info
                    .non_test_scopes
                    .get(scope)
                    .ok_or_else(|| format!("missing base scope `{}`", scope.join("::")))?
                    .close_brace
            };
            let mut block = String::new();
            if !base_clean[..insert_at].ends_with('\n') {
                block.push('\n');
            }
            block.push('\n');
            block.push_str(&append_end.join("\n\n"));
            block.push('\n');
            edits.push((insert_at, insert_at, block));
        }
    }

    Ok(apply_edits(base_clean, edits))
}

/// Build `removed_control` and `restored_tree` when `head` deletes any
/// top-level/scoped `TestItem` OR any inner item at arbitrary nesting depth
/// inside a retained `#[cfg(test)] mod`.
pub(super) fn build_deletion_controls(
    base_clean: &str,
    spliced_clean: &str,
    base_info: &ParsedFile,
    head_info: &ParsedFile,
    extra_namespaces: &BTreeSet<String>,
) -> Result<(Option<String>, Option<String>), String> {
    let head_top_keys: BTreeSet<(&[String], &str, &str)> = head_info
        .test_items
        .iter()
        .filter_map(|h| {
            h.key
                .as_ref()
                .map(|(k, n)| (h.scope.as_slice(), k.as_str(), n.as_str()))
        })
        .collect();
    let head_unkeyed: BTreeSet<(&[String], &str)> = head_info
        .test_items
        .iter()
        .filter(|h| h.key.is_none())
        .map(|h| (h.scope.as_slice(), h.text.as_str()))
        .collect();

    let mut removed_top: Vec<&TestItem> = Vec::new();
    for b in &base_info.test_items {
        let kept = match &b.key {
            Some((k, n)) => head_top_keys.contains(&(b.scope.as_slice(), k.as_str(), n.as_str())),
            None => head_unkeyed.contains(&(b.scope.as_slice(), b.text.as_str())),
        };
        if !kept {
            removed_top.push(b);
        }
    }

    struct RemovedInner<'a> {
        scope: &'a [String],
        mod_name: &'a str,
        sub_path: &'a [String],
        span: Range<usize>,
        text: &'a str,
    }
    let mut removed_inner: Vec<RemovedInner<'_>> = Vec::new();

    for b in &base_info.test_items {
        let (Some(b_mod), Some((_, mod_name))) = (&b.test_mod, &b.key) else {
            continue;
        };
        let Some(h) = head_info.test_items.iter().find(|h| {
            h.scope == b.scope
                && h.test_mod.is_some()
                && h.key.as_ref().map(|(_, n)| n.as_str()) == Some(mod_name.as_str())
        }) else {
            continue;
        };
        let Some(h_mod) = &h.test_mod else { continue };

        let h_keys: BTreeSet<(&[String], &str, &str)> = h_mod
            .inner_items
            .iter()
            .filter_map(|i| {
                i.key
                    .as_ref()
                    .map(|(k, n)| (i.sub_path.as_slice(), k.as_str(), n.as_str()))
            })
            .collect();
        let h_unkeyed: BTreeSet<(&[String], &str)> = h_mod
            .inner_items
            .iter()
            .filter(|i| i.key.is_none())
            .map(|i| (i.sub_path.as_slice(), i.text.as_str()))
            .collect();

        let mut removed_mod_prefixes: Vec<Vec<String>> = Vec::new();
        for bi in &b_mod.inner_items {
            if removed_mod_prefixes
                .iter()
                .any(|pref| bi.sub_path.starts_with(pref.as_slice()))
            {
                continue;
            }
            let kept = match &bi.key {
                Some((k, n)) => h_keys.contains(&(bi.sub_path.as_slice(), k.as_str(), n.as_str())),
                None => h_unkeyed.contains(&(bi.sub_path.as_slice(), bi.text.as_str())),
            };
            if !kept {
                if bi.is_mod_container
                    && let Some((_, child_mod)) = &bi.key
                {
                    let mut pref = bi.sub_path.clone();
                    pref.push(child_mod.clone());
                    removed_mod_prefixes.push(pref);
                }
                removed_inner.push(RemovedInner {
                    scope: b.scope.as_slice(),
                    mod_name: mod_name.as_str(),
                    sub_path: bi.sub_path.as_slice(),
                    span: bi.span.clone(),
                    text: bi.text.as_str(),
                });
            }
        }
    }

    if removed_top.is_empty() && removed_inner.is_empty() {
        return Ok((None, None));
    }

    let mut ctrl_edits: Vec<(usize, usize, String)> = Vec::new();
    for item in &removed_top {
        ctrl_edits.push((item.span.start, item.span.end, String::new()));
    }
    for item in &removed_inner {
        ctrl_edits.push((item.span.start, item.span.end, String::new()));
    }
    let removed_control = apply_edits(base_clean, ctrl_edits);

    let spliced_info = parse_and_index(spliced_clean, None, extra_namespaces)?;
    let mut restore_edits: Vec<(usize, usize, String)> = Vec::new();

    for item in &removed_top {
        let insert_at = if item.scope.is_empty() {
            spliced_clean.len()
        } else {
            spliced_info
                .non_test_scopes
                .get(&item.scope)
                .ok_or_else(|| {
                    format!(
                        "cannot restore removed inline test item into scope `{}`",
                        item.scope.join("::")
                    )
                })?
                .close_brace
        };
        restore_edits.push((insert_at, insert_at, format!("\n{}\n", item.text)));
    }

    for item in &removed_inner {
        let target_mod = spliced_info
            .test_items
            .iter()
            .find(|t| {
                t.scope.as_slice() == item.scope
                    && t.test_mod.is_some()
                    && t.key.as_ref().map(|(_, n)| n.as_str()) == Some(item.mod_name)
            })
            .and_then(|t| t.test_mod.as_ref())
            .ok_or_else(|| {
                format!(
                    "cannot locate test module `{}` in spliced tree to restore removed inner item",
                    item.mod_name
                )
            })?;
        let Some(&insert_at) = target_mod.mod_close_offsets.get(item.sub_path) else {
            return Err(format!(
                "cannot locate nested test module `{}::{}` in spliced tree to restore removed item",
                item.mod_name,
                item.sub_path.join("::")
            ));
        };
        restore_edits.push((insert_at, insert_at, format!("\n{}\n", item.text)));
    }

    let restored_tree = apply_edits(spliced_clean, restore_edits);
    Ok((Some(removed_control), Some(restored_tree)))
}

fn apply_edits(src: &str, mut edits: Vec<(usize, usize, String)>) -> String {
    edits.sort_by_key(|(start, end, _)| (*start, *end));
    let mut out = String::with_capacity(src.len() + 128);
    let mut cursor = 0;
    for (start, end, replacement) in edits {
        if start >= cursor {
            out.push_str(&src[cursor..start]);
            out.push_str(&replacement);
            cursor = end;
        }
    }
    out.push_str(&src[cursor..]);
    out
}

/// Resolve local transitive macro forwarding AND propagate any callee that was
/// NOT already unconditionally defined before the wrapper's definition (plus
/// non-builtin attributes/derives in reachable local macro bodies) into
/// `parsed.item_macros` and `parsed.unknown_attrs`.
pub(super) fn resolve_local_macros(parsed: &mut ParsedFile) {
    let mut local_test_macros = BTreeSet::new();
    let mut local_defs_by_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, def) in parsed.local_macros.iter().enumerate() {
        local_defs_by_name
            .entry(def.name.clone())
            .or_default()
            .push(idx);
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
        if let Some(indices) = local_defs_by_name.get(&name) {
            for &idx in indices {
                let def = &parsed.local_macros[idx];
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
}
