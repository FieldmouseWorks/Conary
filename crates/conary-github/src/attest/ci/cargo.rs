//! Cargo manifest (`Cargo.toml`), `.cargo/config*`, and build-script inspection
//! for negative-run planning.
//!
//! Uses a complete recursive-descent TOML parser (supporting multiline basic
//! `"""..."""` and literal `'''...'''` strings, multiline arrays, inline tables,
//! dotted/quoted keys, and `[table]` / `[[array]]` headers) so manifest target
//! discovery and feature/profile/target diffing cannot be bypassed by TOML
//! formatting.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use super::{Result, git_bytes, inline, removal, tree};

#[derive(Debug, Clone, PartialEq, Eq)]
enum TomlValue {
    Table(BTreeMap<String, TomlValue>),
    Array(Vec<TomlValue>),
    Str(String),
    Scalar(String),
}

/// Extract `(target_paths, build_scripts, parse_ok)` declared in a `Cargo.toml`
/// file via full TOML parsing.
pub(super) fn extract_cargo_paths(src: &str) -> (Vec<String>, Vec<String>, bool) {
    let Ok(root) = parse_toml(src) else {
        return (Vec::new(), Vec::new(), false);
    };
    let mut target_paths = Vec::new();
    let mut build_scripts = Vec::new();

    for pkg_key in ["package", "project"] {
        if let Some(TomlValue::Table(pkg)) = root.get(pkg_key)
            && let Some(TomlValue::Str(build)) = pkg.get("build")
            && !build.is_empty()
        {
            build_scripts.push(build.clone());
            target_paths.push(build.clone());
        }
    }
    if let Some(lib) = root.get("lib") {
        collect_table_path(lib, &mut target_paths);
    }
    for key in ["bin", "test", "bench", "example"] {
        if let Some(val) = root.get(key) {
            collect_table_path(val, &mut target_paths);
        }
    }
    (target_paths, build_scripts, true)
}

fn collect_table_path(val: &TomlValue, out: &mut Vec<String>) {
    match val {
        TomlValue::Table(map) => {
            if let Some(TomlValue::Str(p)) = map.get("path")
                && !p.is_empty()
            {
                out.push(p.clone());
            }
        }
        TomlValue::Array(items) => {
            for item in items {
                collect_table_path(item, out);
            }
        }
        _ => {}
    }
}

/// Fail closed when a PR with production edits (and otherwise no negative run)
/// adds, modifies, or deletes `.cargo/config*`, `build.rs`, any
/// manifest-declared `[package] build = "..."` script, or any transitive
/// `mod`/`include!` helper module of a build script, or changes `Cargo.toml`
/// outside pure non-activating dependency/metadata entries.
pub(super) fn check_cargo_and_config_manifests(
    repo: &Path,
    base: &str,
    head: &str,
    extra_include_names: &BTreeSet<String>,
    all: &[removal::Change],
) -> Result<()> {
    let CargoEntrySources {
        build_script_sources,
        cargo_config_targets,
        cargo_manifest_targets,
        has_unresolved,
    } = collect_cargo_entry_sources(repo, base, head, extra_include_names);
    if has_unresolved {
        return Err(
            "repository contains an unparseable Cargo manifest, unresolvable Cargo/config symlink, or a build script with unresolvable `include!(...)`/`#[path]`/macro/IO dependencies that can activate tests without negative verification".into(),
        );
    }
    let has_any_build_script = !build_script_sources.is_empty();
    for a in all {
        let is_cargo_config =
            is_cargo_config_path(&a.path) || cargo_config_targets.contains(a.path.as_str());
        if is_cargo_config {
            return Err(format!(
                "{}: Cargo config changes (including deletions and symlink targets) can activate `#[cfg]` tests without negative verification",
                a.path
            )
            .into());
        }
        let is_build_script = a.path == "build.rs"
            || a.path.ends_with("/build.rs")
            || build_script_sources.contains(a.path.as_str());
        if is_build_script {
            return Err(format!(
                "{}: build script or build-script helper module changes can emit `cargo::rustc-cfg` and activate tests without negative verification",
                a.path
            )
            .into());
        }
        let is_manifest = a.path == "Cargo.toml"
            || a.path.ends_with("/Cargo.toml")
            || cargo_manifest_targets.contains(a.path.as_str());
        if !is_manifest {
            continue;
        }
        if a.deletes || a.added {
            return Err(format!(
                "{}: added or removed Cargo manifest (or symlink target) can change test targets or features without negative verification",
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
        if cargo_manifest_may_activate_tests(base_src, head_src, has_any_build_script) {
            return Err(format!(
                "{}: Cargo manifest changes outside pure dependency/metadata entries can activate tests (`[[test]]`, `[features]`, `[profile.*]`, `path`, `test`, workspace members, or build-script-visible metadata) without negative verification",
                a.path
            )
            .into());
        }
    }
    Ok(())
}

fn is_cargo_config_path(path: &str) -> bool {
    path == ".cargo/config.toml"
        || path == ".cargo/config"
        || path.ends_with("/.cargo/config.toml")
        || path.ends_with("/.cargo/config")
}

struct CargoEntrySources {
    build_script_sources: BTreeSet<String>,
    cargo_config_targets: BTreeSet<String>,
    cargo_manifest_targets: BTreeSet<String>,
    has_unresolved: bool,
}

/// Transitively collect every build script (`build.rs` and manifest-declared
/// `[package]`/`[project] build = "..."`, including symlinked entry points like
/// `build.rs -> scripts/build.inc`), all its `mod` / `include!` / `include_str!`
/// helper files, and resolved targets of any symlinked `.cargo/config*` or
/// `Cargo.toml` across both `base` and `head`.
fn collect_cargo_entry_sources(
    repo: &Path,
    base: &str,
    head: &str,
    extra_include_names: &BTreeSet<String>,
) -> CargoEntrySources {
    let mut all_build_sources = BTreeSet::new();
    let mut cargo_config_targets = BTreeSet::new();
    let mut cargo_manifest_targets = BTreeSet::new();
    let mut has_unresolved = false;
    for rev in [base, head] {
        let Ok(rev_tree) = tree::TreeIndex::load(repo, rev) else {
            has_unresolved = true;
            continue;
        };
        let mut seen = BTreeSet::new();
        // Queue entries carry `(logical_path, resolved_blob_path)` so `mod` /
        // `include!` inside a symlinked `build.rs -> scripts/build.inc` check
        // relative to BOTH the symlink's directory and the target's directory.
        let mut queue: VecDeque<(String, String)> = VecDeque::new();

        for rel in rev_tree.all_paths() {
            if is_cargo_config_path(rel) {
                match rev_tree.resolve(rel) {
                    Ok(Some(resolved)) => {
                        cargo_config_targets.insert(resolved);
                    }
                    Ok(None) => {}
                    Err(_) => has_unresolved = true,
                }
            }
            if rel == ".cargo" || rel.ends_with("/.cargo") {
                for suffix in ["config.toml", "config"] {
                    let cand = format!("{rel}/{suffix}");
                    match rev_tree.resolve(&cand) {
                        Ok(Some(resolved)) => {
                            cargo_config_targets.insert(resolved);
                        }
                        Ok(None) => {}
                        Err(_) => has_unresolved = true,
                    }
                }
            }
            if rel == "build.rs" || rel.ends_with("/build.rs") {
                all_build_sources.insert(rel.clone());
                match rev_tree.resolve(rel) {
                    Ok(Some(resolved)) => {
                        if seen.insert((rel.clone(), resolved.clone())) {
                            queue.push_back((rel.clone(), resolved));
                        }
                    }
                    Ok(None) => {}
                    Err(_) => has_unresolved = true,
                }
            } else if rel == "Cargo.toml" || rel.ends_with("/Cargo.toml") {
                let resolved_manifest = match rev_tree.resolve(rel) {
                    Ok(Some(r)) => {
                        if r != *rel {
                            cargo_manifest_targets.insert(r.clone());
                        }
                        r
                    }
                    Ok(None) => continue,
                    Err(_) => {
                        has_unresolved = true;
                        continue;
                    }
                };
                let Ok(bytes) = git_bytes(
                    repo,
                    &["cat-file", "blob", &format!("{rev}:{resolved_manifest}")],
                ) else {
                    continue;
                };
                let Ok(src) = std::str::from_utf8(&bytes) else {
                    has_unresolved = true;
                    continue;
                };
                let dir = match rel.rsplit_once('/') {
                    Some((d, _)) => d,
                    None => "",
                };
                let (_, scripts, ok) = extract_cargo_paths(src);
                if !ok {
                    has_unresolved = true;
                }
                for script in scripts {
                    let raw = if dir.is_empty() {
                        script
                    } else {
                        format!("{dir}/{script}")
                    };
                    match rev_tree.resolve(&raw) {
                        Ok(Some(resolved)) => {
                            if seen.insert((raw.clone(), resolved.clone())) {
                                queue.push_back((raw, resolved));
                            }
                        }
                        Ok(None) => {
                            all_build_sources.insert(raw);
                        }
                        Err(_) => has_unresolved = true,
                    }
                }
            }
        }

        while let Some((logical, resolved_path)) = queue.pop_front() {
            all_build_sources.insert(resolved_path.clone());
            all_build_sources.insert(logical.clone());
            let Ok(bytes) = git_bytes(
                repo,
                &["cat-file", "blob", &format!("{rev}:{resolved_path}")],
            ) else {
                continue;
            };
            let Ok(src) = std::str::from_utf8(&bytes) else {
                has_unresolved = true;
                continue;
            };
            let base_paths: Vec<&str> = if logical == resolved_path {
                vec![resolved_path.as_str()]
            } else {
                vec![logical.as_str(), resolved_path.as_str()]
            };
            match inline::extract_external_mods(src) {
                Ok(exts) => {
                    for ext in exts {
                        if ext.has_unresolved_path {
                            has_unresolved = true;
                        }
                        for bp in &base_paths {
                            if let Ok(cands) = inline::external_mod_candidate_paths(bp, &ext) {
                                for cand in cands {
                                    match rev_tree.resolve(&cand) {
                                        Ok(Some(resolved)) => {
                                            if seen.insert((cand.clone(), resolved.clone())) {
                                                queue.push_back((cand, resolved));
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(_) => has_unresolved = true,
                                    }
                                }
                            } else {
                                has_unresolved = true;
                            }
                        }
                    }
                }
                Err(_) => has_unresolved = true,
            }
            let (inc_paths, unresolved_inc, parse_ok) =
                inline::extract_include_paths(src, extra_include_names);
            if unresolved_inc || !parse_ok {
                has_unresolved = true;
            }
            for bp in &base_paths {
                let dir = match bp.rsplit_once('/') {
                    Some((d, _)) => d,
                    None => "",
                };
                for inc in &inc_paths {
                    let raw = if dir.is_empty() {
                        inc.clone()
                    } else {
                        format!("{dir}/{inc}")
                    };
                    match rev_tree.resolve(&raw) {
                        Ok(Some(resolved)) => {
                            if seen.insert((raw.clone(), resolved.clone())) {
                                queue.push_back((raw, resolved));
                            }
                        }
                        Ok(None) => {}
                        Err(_) => has_unresolved = true,
                    }
                }
            }
            let (data_files, unresolved_build) = inline::scan_build_script_file(src);
            if unresolved_build {
                has_unresolved = true;
            }
            for bp in &base_paths {
                let dir = match bp.rsplit_once('/') {
                    Some((d, _)) => d,
                    None => "",
                };
                for df in &data_files {
                    let raw = if dir.is_empty() {
                        df.clone()
                    } else {
                        format!("{dir}/{df}")
                    };
                    match rev_tree.resolve(&raw) {
                        Ok(Some(resolved)) => {
                            all_build_sources.insert(resolved);
                        }
                        Ok(None) => {}
                        Err(_) => has_unresolved = true,
                    }
                }
            }
        }
    }
    CargoEntrySources {
        build_script_sources: all_build_sources,
        cargo_config_targets,
        cargo_manifest_targets,
        has_unresolved,
    }
}

/// Conservative structural TOML diff for `Cargo.toml`: parses both manifests
/// completely (failing closed on any parse error), strips ONLY provably
/// non-activating metadata/lint/pure-version-dependency entries, and returns
/// `true` if anything else differs. When the repository has a build script,
/// `[package]`/`[project]` metadata (such as `version`) is NOT stripped
/// because build scripts can observe `CARGO_PKG_*` via `env!()`.
fn cargo_manifest_may_activate_tests(base: &str, head: &str, has_build_script: bool) -> bool {
    let (Ok(mut base_tbl), Ok(mut head_tbl)) = (parse_toml(base), parse_toml(head)) else {
        return true;
    };
    strip_non_activating(&mut base_tbl, has_build_script);
    strip_non_activating(&mut head_tbl, has_build_script);
    base_tbl != head_tbl
}

fn strip_non_activating(root: &mut BTreeMap<String, TomlValue>, has_build_script: bool) {
    root.remove("lints");
    if !has_build_script {
        for pkg_key in ["package", "project"] {
            if let Some(TomlValue::Table(pkg)) = root.get_mut(pkg_key) {
                strip_safe_package_meta(pkg);
            }
        }
    }
    for dep_key in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(TomlValue::Table(deps)) = root.get_mut(dep_key) {
            strip_safe_deps(deps);
        }
    }
    if let Some(TomlValue::Table(ws)) = root.get_mut("workspace") {
        ws.remove("lints");
        if !has_build_script && let Some(TomlValue::Table(pkg)) = ws.get_mut("package") {
            strip_safe_package_meta(pkg);
        }
        if let Some(TomlValue::Table(deps)) = ws.get_mut("dependencies") {
            strip_safe_deps(deps);
        }
    }
}

fn strip_safe_package_meta(pkg: &mut BTreeMap<String, TomlValue>) {
    // `edition` is intentionally NOT stripped: switching editions (e.g. 2015 ->
    // 2018) changes Cargo target/test auto-discovery semantics.
    for key in [
        "version",
        "description",
        "authors",
        "license",
        "license-file",
        "rust-version",
        "repository",
        "homepage",
        "documentation",
        "readme",
        "keywords",
        "categories",
        "publish",
    ] {
        pkg.remove(key);
    }
}

fn strip_safe_deps(deps: &mut BTreeMap<String, TomlValue>) {
    deps.retain(|_, val| match val {
        TomlValue::Str(_) => false,
        TomlValue::Table(spec) => {
            // Keep (treat as sensitive) any dependency specifying `features`,
            // `default-features`, `optional`, `path`, `workspace`, or `package`.
            spec.keys().any(|k| {
                matches!(
                    k.as_str(),
                    "features" | "default-features" | "optional" | "path" | "workspace" | "package"
                )
            })
        }
        _ => true,
    });
}

// ---------------------------------------------------------------------------
// Minimal complete recursive-descent TOML parser (no external crate needed)
// ---------------------------------------------------------------------------

struct Parser<'a> {
    src: &'a str,
    pos: usize,
}

fn parse_toml(src: &str) -> std::result::Result<BTreeMap<String, TomlValue>, String> {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let mut p = Parser { src, pos: 0 };
    let mut root = BTreeMap::new();
    let mut current_path: Vec<(String, bool)> = Vec::new(); // (segment, is_last_of_array_table)

    loop {
        p.skip_ws_and_comments();
        if p.eof() {
            break;
        }
        if p.peek_str("[[") {
            p.pos += 2;
            let keys = p.parse_dotted_key()?;
            p.skip_inline_ws();
            if !p.consume_str("]]") {
                return Err("expected `]]` in TOML array table header".into());
            }
            p.expect_eol()?;
            ensure_array_table(&mut root, &keys)?;
            current_path = keys
                .into_iter()
                .enumerate()
                .map(|(i, k)| (k, i == 0))
                .collect();
            let last_idx = current_path.len() - 1;
            for (i, (_, is_arr)) in current_path.iter_mut().enumerate() {
                *is_arr = i == last_idx;
            }
        } else if p.peek_byte() == Some(b'[') {
            p.pos += 1;
            let keys = p.parse_dotted_key()?;
            p.skip_inline_ws();
            if p.peek_byte() != Some(b']') {
                return Err("expected `]` in TOML table header".into());
            }
            p.pos += 1;
            p.expect_eol()?;
            ensure_table(&mut root, &keys)?;
            current_path = keys.into_iter().map(|k| (k, false)).collect();
        } else {
            let keys = p.parse_dotted_key()?;
            p.skip_inline_ws();
            if p.peek_byte() != Some(b'=') {
                return Err("expected `=` in TOML assignment".into());
            }
            p.pos += 1;
            p.skip_inline_ws();
            let val = p.parse_value()?;
            p.expect_eol()?;
            let target = resolve_current_table(&mut root, &current_path)?;
            insert_dotted(target, &keys, val)?;
        }
    }
    Ok(root)
}

fn ensure_table(
    mut cur: &mut BTreeMap<String, TomlValue>,
    keys: &[String],
) -> std::result::Result<(), String> {
    for k in keys {
        let entry = cur
            .entry(k.clone())
            .or_insert_with(|| TomlValue::Table(BTreeMap::new()));
        cur = match entry {
            TomlValue::Table(t) => t,
            TomlValue::Array(arr) => match arr.last_mut() {
                Some(TomlValue::Table(t)) => t,
                _ => return Err("TOML key conflict with array".into()),
            },
            _ => return Err("TOML key conflict with non-table".into()),
        };
    }
    Ok(())
}

fn ensure_array_table(
    mut cur: &mut BTreeMap<String, TomlValue>,
    keys: &[String],
) -> std::result::Result<(), String> {
    let (last, prefix) = keys.split_last().ok_or("empty TOML array table header")?;
    for k in prefix {
        let entry = cur
            .entry(k.clone())
            .or_insert_with(|| TomlValue::Table(BTreeMap::new()));
        cur = match entry {
            TomlValue::Table(t) => t,
            TomlValue::Array(arr) => match arr.last_mut() {
                Some(TomlValue::Table(t)) => t,
                _ => return Err("TOML array table conflict".into()),
            },
            _ => return Err("TOML array table conflict".into()),
        };
    }
    let entry = cur
        .entry(last.clone())
        .or_insert_with(|| TomlValue::Array(Vec::new()));
    match entry {
        TomlValue::Array(arr) => {
            arr.push(TomlValue::Table(BTreeMap::new()));
            Ok(())
        }
        _ => Err("TOML key already exists as non-array".into()),
    }
}

fn resolve_current_table<'a>(
    mut cur: &'a mut BTreeMap<String, TomlValue>,
    path: &[(String, bool)],
) -> std::result::Result<&'a mut BTreeMap<String, TomlValue>, String> {
    for (k, _) in path {
        let entry = cur
            .get_mut(k)
            .ok_or_else(|| format!("missing TOML table `{k}`"))?;
        cur = match entry {
            TomlValue::Table(t) => t,
            TomlValue::Array(arr) => match arr.last_mut() {
                Some(TomlValue::Table(t)) => t,
                _ => return Err("TOML array table missing last element".into()),
            },
            _ => return Err("TOML path does not resolve to table".into()),
        };
    }
    Ok(cur)
}

fn insert_dotted(
    mut cur: &mut BTreeMap<String, TomlValue>,
    keys: &[String],
    val: TomlValue,
) -> std::result::Result<(), String> {
    let (last, prefix) = keys.split_last().ok_or("empty TOML key")?;
    for k in prefix {
        let entry = cur
            .entry(k.clone())
            .or_insert_with(|| TomlValue::Table(BTreeMap::new()));
        cur = match entry {
            TomlValue::Table(t) => t,
            TomlValue::Array(arr) => match arr.last_mut() {
                Some(TomlValue::Table(t)) => t,
                _ => return Err("TOML dotted key conflict".into()),
            },
            _ => return Err("TOML dotted key conflict".into()),
        };
    }
    cur.insert(last.clone(), val);
    Ok(())
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn peek_byte(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    fn peek_str(&self, s: &str) -> bool {
        self.rest().starts_with(s)
    }

    fn consume_str(&mut self, s: &str) -> bool {
        if self.peek_str(s) {
            self.pos += s.len();
            true
        } else {
            false
        }
    }

    fn skip_inline_ws(&mut self) {
        while matches!(self.peek_byte(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            while matches!(self.peek_byte(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
                self.pos += 1;
            }
            if self.peek_byte() == Some(b'#') {
                while let Some(b) = self.peek_byte() {
                    self.pos += 1;
                    if b == b'\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    fn expect_eol(&mut self) -> std::result::Result<(), String> {
        self.skip_inline_ws();
        if self.peek_byte() == Some(b'#') {
            while let Some(b) = self.peek_byte() {
                self.pos += 1;
                if b == b'\n' {
                    return Ok(());
                }
            }
            return Ok(());
        }
        match self.peek_byte() {
            None => Ok(()),
            Some(b'\n') => {
                self.pos += 1;
                Ok(())
            }
            Some(b'\r') => {
                self.pos += 1;
                if self.peek_byte() == Some(b'\n') {
                    self.pos += 1;
                }
                Ok(())
            }
            _ => {
                let preview: String = self.rest().chars().take(20).collect();
                Err(format!("unexpected trailing TOML token near {preview:?}"))
            }
        }
    }

    fn parse_dotted_key(&mut self) -> std::result::Result<Vec<String>, String> {
        let mut parts = Vec::new();
        loop {
            self.skip_inline_ws();
            parts.push(self.parse_key_segment()?);
            self.skip_inline_ws();
            if self.peek_byte() == Some(b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(parts)
    }

    fn parse_key_segment(&mut self) -> std::result::Result<String, String> {
        match self.peek_byte() {
            Some(b'"') => self.parse_basic_string(),
            Some(b'\'') => self.parse_literal_string(),
            Some(_) => {
                let start = self.pos;
                while let Some(b) = self.peek_byte() {
                    if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if self.pos == start {
                    return Err("expected TOML key".into());
                }
                Ok(self.src[start..self.pos].to_owned())
            }
            None => Err("unexpected EOF expecting TOML key".into()),
        }
    }

    fn parse_value(&mut self) -> std::result::Result<TomlValue, String> {
        if self.peek_str("\"\"\"") {
            Ok(TomlValue::Str(self.parse_multiline_basic_string()?))
        } else if self.peek_str("'''") {
            Ok(TomlValue::Str(self.parse_multiline_literal_string()?))
        } else if self.peek_byte() == Some(b'"') {
            Ok(TomlValue::Str(self.parse_basic_string()?))
        } else if self.peek_byte() == Some(b'\'') {
            Ok(TomlValue::Str(self.parse_literal_string()?))
        } else if self.peek_byte() == Some(b'[') {
            self.parse_array()
        } else if self.peek_byte() == Some(b'{') {
            self.parse_inline_table()
        } else {
            let start = self.pos;
            while let Some(b) = self.peek_byte() {
                if matches!(b, b',' | b']' | b'}' | b'#' | b'\r' | b'\n') {
                    break;
                }
                self.pos += 1;
            }
            let raw = self.src[start..self.pos].trim();
            if raw.is_empty() {
                return Err("expected TOML value".into());
            }
            Ok(TomlValue::Scalar(raw.to_owned()))
        }
    }

    fn parse_array(&mut self) -> std::result::Result<TomlValue, String> {
        self.pos += 1; // `[`
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.peek_byte() == Some(b']') {
                self.pos += 1;
                return Ok(TomlValue::Array(items));
            }
            items.push(self.parse_value()?);
            self.skip_ws_and_comments();
            if self.peek_byte() == Some(b',') {
                self.pos += 1;
            } else if self.peek_byte() == Some(b']') {
                self.pos += 1;
                return Ok(TomlValue::Array(items));
            } else {
                return Err("expected `,` or `]` in TOML array".into());
            }
        }
    }

    fn parse_inline_table(&mut self) -> std::result::Result<TomlValue, String> {
        self.pos += 1; // `{`
        let mut map = BTreeMap::new();
        loop {
            self.skip_ws_and_comments();
            if self.peek_byte() == Some(b'}') {
                self.pos += 1;
                return Ok(TomlValue::Table(map));
            }
            let keys = self.parse_dotted_key()?;
            self.skip_ws_and_comments();
            if self.peek_byte() != Some(b'=') {
                return Err("expected `=` in TOML inline table".into());
            }
            self.pos += 1;
            self.skip_ws_and_comments();
            let val = self.parse_value()?;
            insert_dotted(&mut map, &keys, val)?;
            self.skip_ws_and_comments();
            if self.peek_byte() == Some(b',') {
                self.pos += 1;
            } else if self.peek_byte() == Some(b'}') {
                self.pos += 1;
                return Ok(TomlValue::Table(map));
            } else {
                return Err("expected `,` or `}` in TOML inline table".into());
            }
        }
    }

    fn parse_literal_string(&mut self) -> std::result::Result<String, String> {
        self.pos += 1; // `'`
        let start = self.pos;
        while let Some(ch) = self.rest().chars().next() {
            if ch == '\'' {
                let s = self.src[start..self.pos].to_owned();
                self.pos += 1;
                return Ok(s);
            }
            if ch == '\n' || ch == '\r' {
                return Err("unterminated single-line TOML literal string".into());
            }
            self.pos += ch.len_utf8();
        }
        Err("unterminated TOML literal string".into())
    }

    fn parse_multiline_literal_string(&mut self) -> std::result::Result<String, String> {
        self.pos += 3; // `'''`
        if self.peek_byte() == Some(b'\r') && self.rest().starts_with("\r\n") {
            self.pos += 2;
        } else if self.peek_byte() == Some(b'\n') {
            self.pos += 1;
        }
        let start = self.pos;
        while let Some(ch) = self.rest().chars().next() {
            if ch == '\'' && self.peek_str("'''") {
                let mut quotes = 0;
                while self.src.as_bytes().get(self.pos + quotes) == Some(&b'\'') && quotes < 5 {
                    quotes += 1;
                }
                let extra = quotes - 3;
                let s = self.src[start..self.pos + extra].to_owned();
                self.pos += quotes;
                return Ok(s);
            }
            self.pos += ch.len_utf8();
        }
        Err("unterminated TOML multiline literal string".into())
    }

    fn parse_basic_string(&mut self) -> std::result::Result<String, String> {
        self.pos += 1; // `"`
        let mut out = String::new();
        while !self.eof() {
            let ch = self.rest().chars().next().unwrap();
            self.pos += ch.len_utf8();
            match ch {
                '"' => return Ok(out),
                '\n' | '\r' => return Err("unterminated single-line TOML basic string".into()),
                '\\' => out.push(self.parse_escape()?),
                c => out.push(c),
            }
        }
        Err("unterminated TOML basic string".into())
    }

    fn parse_multiline_basic_string(&mut self) -> std::result::Result<String, String> {
        self.pos += 3; // `"""`
        if self.peek_byte() == Some(b'\r') && self.rest().starts_with("\r\n") {
            self.pos += 2;
        } else if self.peek_byte() == Some(b'\n') {
            self.pos += 1;
        }
        let mut out = String::new();
        while !self.eof() {
            if self.peek_str("\"\"\"") {
                let mut quotes = 0;
                while self.src.as_bytes().get(self.pos + quotes) == Some(&b'"') && quotes < 5 {
                    quotes += 1;
                }
                for _ in 0..(quotes - 3) {
                    out.push('"');
                }
                self.pos += quotes;
                return Ok(out);
            }
            let ch = self.rest().chars().next().unwrap();
            self.pos += ch.len_utf8();
            if ch == '\\' {
                // Line-ending backslash trims trailing whitespace & newlines.
                let save = self.pos;
                self.skip_inline_ws();
                if matches!(self.peek_byte(), Some(b'\n' | b'\r')) {
                    while matches!(self.peek_byte(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
                        self.pos += 1;
                    }
                } else {
                    self.pos = save;
                    out.push(self.parse_escape()?);
                }
            } else {
                out.push(ch);
            }
        }
        Err("unterminated TOML multiline basic string".into())
    }

    fn parse_escape(&mut self) -> std::result::Result<char, String> {
        let Some(esc) = self.rest().chars().next() else {
            return Err("unexpected EOF in TOML escape".into());
        };
        self.pos += esc.len_utf8();
        match esc {
            '"' => Ok('"'),
            '\\' => Ok('\\'),
            'b' => Ok('\u{0008}'),
            'e' => Ok('\u{001B}'),
            'f' => Ok('\u{000C}'),
            'n' => Ok('\n'),
            'r' => Ok('\r'),
            't' => Ok('\t'),
            'x' => self.parse_hex_char(2),
            'u' => self.parse_hex_char(4),
            'U' => self.parse_hex_char(8),
            other => Err(format!("invalid TOML escape `\\{other}`")),
        }
    }

    fn parse_hex_char(&mut self, len: usize) -> std::result::Result<char, String> {
        let Some(hex) = self.rest().get(..len) else {
            return Err("invalid or truncated TOML unicode escape".into());
        };
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid TOML unicode escape".into());
        }
        self.pos += len;
        let code = u32::from_str_radix(hex, 16).map_err(|_| "invalid TOML unicode escape")?;
        char::from_u32(code).ok_or_else(|| "invalid unicode scalar in TOML".into())
    }
}
