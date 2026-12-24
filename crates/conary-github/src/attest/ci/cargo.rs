//! Cargo manifest (`Cargo.toml`), `.cargo/config*`, and build-script inspection
//! for negative-run planning.

use std::collections::BTreeSet;
use std::path::Path;

use super::{Result, git_bytes, inline, removal};

/// Extract `(target_paths, build_scripts)` declared in a `Cargo.toml` file,
/// handling bare, double-quoted, and single-quoted keys (including dotted keys
/// like `lib."path" = "..."` and inline tables `{ "path" = "..." }`).
pub(super) fn extract_cargo_paths(src: &str) -> (Vec<String>, Vec<String>) {
    let mut target_paths = Vec::new();
    let mut build_scripts = Vec::new();
    let mut section = String::new();

    for raw in src.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(hdr) = parse_section_header(line) {
            section = hdr;
            continue;
        }
        for (key_path, val) in extract_key_string_values(line) {
            let last = key_path.last().map(String::as_str).unwrap_or("");
            let is_pkg =
                section == "package" || key_path.first().map(String::as_str) == Some("package");
            if last == "build" && is_pkg {
                if !val.is_empty() {
                    build_scripts.push(val.clone());
                    target_paths.push(val);
                }
            } else if last == "path" && !val.is_empty() {
                target_paths.push(val);
            }
        }
    }
    (target_paths, build_scripts)
}

/// Fail closed when a PR with production edits (and otherwise no negative run)
/// adds, modifies, or deletes `.cargo/config*`, `build.rs`, or any
/// manifest-declared `[package] build = "..."` script, or changes `Cargo.toml`
/// outside pure non-activating dependency/metadata entries.
pub(super) fn check_cargo_and_config_manifests(
    repo: &Path,
    base: &str,
    head: &str,
    all: &[removal::Change],
) -> Result<()> {
    let custom_build_scripts = collect_custom_build_scripts(repo, base, head);
    for a in all {
        let is_cargo_config = a.path == ".cargo/config.toml"
            || a.path == ".cargo/config"
            || a.path.ends_with("/.cargo/config.toml")
            || a.path.ends_with("/.cargo/config");
        if is_cargo_config {
            return Err(format!(
                "{}: Cargo config changes (including deletions) can activate `#[cfg]` tests without negative verification",
                a.path
            )
            .into());
        }
        let is_build_script = a.path == "build.rs"
            || a.path.ends_with("/build.rs")
            || custom_build_scripts.contains(a.path.as_str());
        if is_build_script {
            return Err(format!(
                "{}: build script changes can emit `cargo::rustc-cfg` and activate tests without negative verification",
                a.path
            )
            .into());
        }
        if a.deletes {
            continue;
        }
        let is_manifest = a.path == "Cargo.toml" || a.path.ends_with("/Cargo.toml");
        if !is_manifest {
            continue;
        }
        if a.added {
            return Err(format!(
                "{}: added Cargo manifest can declare `[[test]]` targets or features without negative verification",
                a.path
            )
            .into());
        }
        let base_bytes = git_bytes(repo, &["cat-file", "blob", &a.was_id])?;
        let head_bytes = git_bytes(repo, &["cat-file", "blob", &a.id])?;
        let (Ok(base_src), Ok(head_src)) = (
            std::str::from_utf8(&base_bytes),
            std::str::from_utf8(&head_bytes),
        ) else {
            return Err(format!("{}: non-UTF-8 Cargo manifest", a.path).into());
        };
        if cargo_manifest_may_activate_tests(base_src, head_src) {
            return Err(format!(
                "{}: Cargo manifest changes outside pure dependency/metadata entries can activate tests (`[[test]]`, `[features]`, `[profile.*]`, `path`, `test`, workspace members) without negative verification",
                a.path
            )
            .into());
        }
    }
    Ok(())
}

fn collect_custom_build_scripts(repo: &Path, base: &str, head: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for rev in [base, head] {
        let Ok(ls) = super::git(repo, &["ls-tree", "-r", "-z", "--name-only", rev]) else {
            continue;
        };
        for rel in ls.split('\0') {
            if rel != "Cargo.toml" && !rel.ends_with("/Cargo.toml") {
                continue;
            }
            let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{rev}:{rel}")]) else {
                continue;
            };
            let Ok(src) = std::str::from_utf8(&bytes) else {
                continue;
            };
            let dir = match rel.rsplit_once('/') {
                Some((d, _)) => d,
                None => "",
            };
            let (_, scripts) = extract_cargo_paths(src);
            for script in scripts {
                let raw = if dir.is_empty() {
                    script
                } else {
                    format!("{dir}/{script}")
                };
                if let Some(norm) = inline::normalize_rel_path(&raw) {
                    out.insert(norm);
                }
            }
        }
    }
    out
}

/// Conservative allowlist diff for `Cargo.toml`: returns `true` (potentially
/// test-activating) unless EVERY non-comment entry outside the strict
/// non-activating allowlist is identical between `base` and `head`.
fn cargo_manifest_may_activate_tests(base: &str, head: &str) -> bool {
    let extract_sensitive = |src: &str| -> Vec<(String, String)> {
        let mut section = String::new();
        let mut sensitive = Vec::new();
        let mut in_multiline = false;
        for raw in src.lines() {
            let trimmed = strip_toml_comment(raw).trim();
            if in_multiline {
                sensitive.push((section.clone(), trimmed.to_owned()));
                if trimmed.contains("\"\"\"") || trimmed.contains("'''") {
                    in_multiline = false;
                }
                continue;
            }
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.contains("\"\"\"") || trimmed.contains("'''") {
                in_multiline = true;
                sensitive.push((section.clone(), trimmed.to_owned()));
                continue;
            }
            if trimmed.starts_with('[') && !trimmed.starts_with("[[") {
                if let Some(hdr) = parse_section_header(trimmed) {
                    section = hdr;
                } else {
                    sensitive.push((section.clone(), trimmed.to_owned()));
                }
                continue;
            }
            if trimmed.starts_with("[[") {
                if let Some(hdr) = parse_section_header(trimmed) {
                    section = hdr;
                }
                sensitive.push((section.clone(), trimmed.to_owned()));
                continue;
            }
            let safe_dep_section = matches!(
                section.as_str(),
                "dependencies"
                    | "dev-dependencies"
                    | "build-dependencies"
                    | "workspace.dependencies"
            );
            let safe_lint = matches!(section.as_str(), "lints" | "workspace.lints")
                || section.starts_with("lints.")
                || section.starts_with("workspace.lints.");
            let safe_pkg_meta = matches!(section.as_str(), "package" | "workspace.package")
                && trimmed.split_once('=').is_some_and(|(k, _)| {
                    matches!(
                        k.trim(),
                        "version"
                            | "description"
                            | "authors"
                            | "license"
                            | "license-file"
                            | "edition"
                            | "rust-version"
                            | "repository"
                            | "homepage"
                            | "documentation"
                            | "readme"
                            | "keywords"
                            | "categories"
                            | "publish"
                    )
                });
            // Even inside dependency tables, reject `features`, `path`,
            // `optional`, or backslash escapes (which could obfuscate keys).
            let is_safe = safe_lint
                || safe_pkg_meta
                || (safe_dep_section
                    && !trimmed.contains("features")
                    && !trimmed.contains("path")
                    && !trimmed.contains("optional")
                    && !trimmed.contains('\\'));
            if !is_safe {
                sensitive.push((section.clone(), trimmed.to_owned()));
            }
        }
        sensitive
    };
    extract_sensitive(base) != extract_sensitive(head)
}

fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut in_double = false;
    let mut in_single = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'#' if !in_double && !in_single => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn parse_section_header(line: &str) -> Option<String> {
    if let Some(rest) = line.strip_prefix("[[")
        && let Some(inner) = rest.strip_suffix("]]")
    {
        let parts = parse_dotted_key(inner.trim())?;
        return Some(format!("[[{}]]", parts.join(".")));
    }
    if let Some(rest) = line.strip_prefix('[')
        && !rest.starts_with('[')
        && let Some(inner) = rest.strip_suffix(']')
    {
        let parts = parse_dotted_key(inner.trim())?;
        return Some(parts.join("."));
    }
    None
}

fn parse_dotted_key(mut s: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    loop {
        s = s.trim_start();
        if s.is_empty() {
            return None;
        }
        let (part, rest) = if s.starts_with('"') {
            parse_basic_string(s)?
        } else if s.starts_with('\'') {
            parse_literal_string(s)?
        } else {
            let end = s
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
                .unwrap_or(s.len());
            if end == 0 {
                return None;
            }
            (s[..end].to_owned(), &s[end..])
        };
        parts.push(part);
        let rest = rest.trim_start();
        if let Some(after_dot) = rest.strip_prefix('.') {
            s = after_dot;
        } else if rest.is_empty() {
            return Some(parts);
        } else {
            return None;
        }
    }
}

/// Extract `(dotted_key, string_value)` pairs from a TOML assignment line,
/// descending into inline tables `{ ... }`.
fn extract_key_string_values(line: &str) -> Vec<(Vec<String>, String)> {
    let mut out = Vec::new();
    extract_assignments(line, &[], &mut out);
    out
}

fn extract_assignments(mut s: &str, prefix: &[String], out: &mut Vec<(Vec<String>, String)>) {
    loop {
        s = s.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        if s.is_empty() {
            break;
        }
        let Some((key_parts, after_key)) = consume_dotted_key_before_eq(s) else {
            break;
        };
        let mut full_key = prefix.to_vec();
        full_key.extend(key_parts);
        let val = after_key.trim_start();
        if val.starts_with('"') {
            if let Some((text, rest)) = parse_basic_string(val) {
                out.push((full_key, text));
                s = rest;
                continue;
            }
            break;
        } else if val.starts_with('\'') {
            if let Some((text, rest)) = parse_literal_string(val) {
                out.push((full_key, text));
                s = rest;
                continue;
            }
            break;
        } else if let Some(inner_start) = val.strip_prefix('{') {
            if let Some((inside, rest)) = split_balanced(inner_start, b'{', b'}') {
                extract_assignments(inside, &full_key, out);
                s = rest;
                continue;
            }
            break;
        } else if let Some(arr_start) = val.strip_prefix('[') {
            if let Some((inside, rest)) = split_balanced(arr_start, b'[', b']') {
                // Handle inline array of tables like `test = [{ path = "..." }]`.
                let mut rem = inside;
                while let Some(brace) = rem.find('{') {
                    if let Some((obj, after)) = split_balanced(&rem[brace + 1..], b'{', b'}') {
                        extract_assignments(obj, &full_key, out);
                        rem = after;
                    } else {
                        break;
                    }
                }
                s = rest;
                continue;
            }
            break;
        } else {
            let end = val.find(',').unwrap_or(val.len());
            s = &val[end..];
        }
    }
}

fn consume_dotted_key_before_eq(s: &str) -> Option<(Vec<String>, &str)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut in_double = false;
    let mut in_single = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'=' if !in_double && !in_single => {
                let key = parse_dotted_key(s[..i].trim())?;
                return Some((key, &s[i + 1..]));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn split_balanced(s: &str, open: u8, close: u8) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut depth = 1usize;
    let mut i = 0;
    let mut in_double = false;
    let mut in_single = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else if b == b'"' {
            in_double = true;
        } else if b == b'\'' {
            in_single = true;
        } else if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some((&s[..i], &s[i + 1..]));
            }
        }
        i += 1;
    }
    None
}

fn parse_literal_string(s: &str) -> Option<(String, &str)> {
    let rest = s.strip_prefix('\'')?;
    let end = rest.find('\'')?;
    Some((rest[..end].to_owned(), &rest[end + 1..]))
}

fn parse_basic_string(s: &str) -> Option<(String, &str)> {
    let rest = s.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Some((out, &rest[idx + 1..])),
            '\\' => {
                let (_, esc) = chars.next()?;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let hex: String = chars.by_ref().take(4).map(|(_, c)| c).collect();
                        if hex.len() != 4 {
                            return None;
                        }
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        out.push(char::from_u32(code)?);
                    }
                    'U' => {
                        let hex: String = chars.by_ref().take(8).map(|(_, c)| c).collect();
                        if hex.len() != 8 {
                            return None;
                        }
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        out.push(char::from_u32(code)?);
                    }
                    other => out.push(other),
                }
            }
            c => out.push(c),
        }
    }
    None
}
