//! Minimal complete recursive-descent TOML parser for `Cargo.toml` and
//! `.cargo/config*` inspection (supporting UTF-8 BOMs, multiline basic/literal
//! strings, `\xNN`/`\e`/`\u`/`\U` escapes, multiline arrays, inline tables,
//! dotted/quoted keys, and `[table]`/`[[array]]` headers).

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TomlValue {
    Table(BTreeMap<String, TomlValue>),
    Array(Vec<TomlValue>),
    Str(String),
    Scalar(String),
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
}

pub(super) fn parse_toml(src: &str) -> std::result::Result<BTreeMap<String, TomlValue>, String> {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let mut p = Parser { src, pos: 0 };
    let mut root = BTreeMap::new();
    let mut current_path: Vec<(String, bool)> = Vec::new();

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
        self.pos += 1;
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
        self.pos += 1;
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
        self.pos += 1;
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
        self.pos += 3;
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
        self.pos += 1;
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
        self.pos += 3;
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

/// Return true if a `Cargo.toml` defines a Cargo package (`[package]` or
/// `[project]`, not a virtual `[workspace]`-only root).
pub(super) fn has_package_section(src: &str) -> bool {
    let Ok(root) = parse_toml(src) else {
        return false;
    };
    matches!(root.get("package"), Some(TomlValue::Table(_)))
        || matches!(root.get("project"), Some(TomlValue::Table(_)))
}

/// Return true if a `Cargo.toml` defines a package whose `tests/*.rs` /
/// `tests/*/main.rs` integration tests are auto-discovered by Cargo:
/// - Must define `[package]` or `[project]` (not a virtual `[workspace]`).
/// - Explicit `autotests = true` / `false` wins.
/// - Otherwise on Edition 2015 (absent or `"2015"`), explicit `[[test]]`
///   entries suppress auto-discovery; on Edition 2018+, auto-discovery is on.
pub(super) fn has_auto_integration_tests(src: &str) -> bool {
    let Ok(root) = parse_toml(src) else {
        return false;
    };
    for pkg_key in ["package", "project"] {
        if let Some(TomlValue::Table(pkg)) = root.get(pkg_key) {
            let autotests = match pkg.get("autotests") {
                Some(TomlValue::Scalar(s)) if s == "false" => Some(false),
                Some(TomlValue::Scalar(s)) if s == "true" => Some(true),
                _ => None,
            };
            if let Some(explicit) = autotests {
                return explicit;
            }
            let is_2015 = match pkg.get("edition") {
                None => true,
                Some(TomlValue::Str(e)) => e == "2015",
                _ => false,
            };
            return !(is_2015 && root.contains_key("test"));
        }
    }
    false
}

pub(super) fn cargo_manifest_may_activate_tests(
    base: &str,
    head: &str,
    has_build_script: bool,
) -> bool {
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
    for dep_key in [
        "dependencies",
        "dev-dependencies",
        "dev_dependencies",
        "build-dependencies",
        "build_dependencies",
    ] {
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
        TomlValue::Table(spec) => spec.keys().any(|k| {
            matches!(
                k.as_str(),
                "features"
                    | "default-features"
                    | "default_features"
                    | "optional"
                    | "path"
                    | "workspace"
                    | "package"
            )
        }),
        _ => true,
    });
}

/// Extract `[[test]]` paths that are NOT unconditionally run by ordinary
/// `cargo test` (i.e. carry non-empty `required-features`/`required_features`
/// or set `test = false`), returning both explicit `path` and implicit
/// `tests/<name>.rs` / `tests/<name>/main.rs` candidates.
pub(super) fn extract_gated_or_disabled_test_targets(src: &str) -> Vec<String> {
    let Ok(root) = parse_toml(src) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let Some(val) = root.get("test") else {
        return out;
    };
    let tables: Vec<&BTreeMap<String, TomlValue>> = match val {
        TomlValue::Table(t) => vec![t],
        TomlValue::Array(arr) => arr
            .iter()
            .filter_map(|v| match v {
                TomlValue::Table(t) => Some(t),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    for tbl in tables {
        let disabled = matches!(tbl.get("test"), Some(TomlValue::Scalar(s)) if s == "false");
        let gated = ["required-features", "required_features"]
            .iter()
            .any(|k| matches!(tbl.get(*k), Some(TomlValue::Array(items)) if !items.is_empty()));
        if !disabled && !gated {
            continue;
        }
        if let Some(TomlValue::Str(p)) = tbl.get("path")
            && !p.is_empty()
        {
            out.push(p.clone());
        } else if let Some(TomlValue::Str(name)) = tbl.get("name")
            && !name.is_empty()
        {
            out.push(format!("tests/{name}.rs"));
            out.push(format!("tests/{name}/main.rs"));
        }
    }
    out
}

fn is_valid_cargo_target_stem(stem: &str) -> bool {
    !stem.is_empty() && !stem.starts_with('.')
}

/// Whether `path` is a Cargo unconditionally active integration-test binary
/// root (`tests/<stem>.rs` or `tests/<stem>/main.rs` directly under a Cargo
/// package root with `autotests` enabled, or repo root when no `Cargo.toml`
/// exists, and NOT gated by `required-features` or `test = false`).
pub(super) fn is_cargo_integration_test_root(
    path: &str,
    manifest_dirs: &std::collections::BTreeSet<String>,
    gated_test_paths: &std::collections::BTreeSet<String>,
) -> bool {
    if gated_test_paths.contains(path) {
        return false;
    }
    let (prefix, after_tests) = if let Some(rest) = path.strip_prefix("tests/") {
        ("", rest)
    } else if let Some((pref, rest)) = path.rsplit_once("/tests/") {
        (pref, rest)
    } else {
        return false;
    };
    if manifest_dirs.is_empty() {
        if !prefix.is_empty() {
            return false;
        }
    } else if !manifest_dirs.contains(prefix) {
        return false;
    }
    let Some(rest) = after_tests.strip_suffix(".rs") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        [stem] => is_valid_cargo_target_stem(stem),
        [dir, "main"] => is_valid_cargo_target_stem(dir),
        _ => false,
    }
}

/// Whether the test changes add or change a test beyond pure moves. An
/// added test path is a move only when the same revision deletes a test
/// path with the identical mode, blob ID, and Cargo integration-test root
/// class, each deletion accounting for one addition at most.
pub(super) fn adds_tests(
    tests: &[super::removal::Change],
    base_manifest_dirs: &std::collections::BTreeSet<String>,
    base_gated_tests: &std::collections::BTreeSet<String>,
    head_manifest_dirs: &std::collections::BTreeSet<String>,
    head_gated_tests: &std::collections::BTreeSet<String>,
) -> bool {
    let mut deleted = std::collections::HashMap::<(&str, &str, bool), usize>::new();
    for change in tests.iter().filter(|c| c.deletes) {
        *deleted
            .entry((
                &change.was_mode,
                &change.was_id,
                is_cargo_integration_test_root(&change.path, base_manifest_dirs, base_gated_tests),
            ))
            .or_default() += 1;
    }
    tests.iter().any(|change| {
        if change.deletes {
            return false;
        }
        if !change.added {
            return true;
        }
        match deleted.get_mut(&(
            change.mode.as_str(),
            change.id.as_str(),
            is_cargo_integration_test_root(&change.path, head_manifest_dirs, head_gated_tests),
        )) {
            Some(left) if *left > 0 => {
                *left -= 1;
                false
            }
            _ => true,
        }
    })
}
