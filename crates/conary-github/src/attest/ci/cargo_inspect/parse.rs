//! Parsing helpers for Cargo JSON artifacts, rustc `.d` dep-info files,
//! `build.rs` `rerun-if-changed` directives, libtest `--list` output, and
//! stable `rustc --emit=mir` blocks.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use super::super::Result;
use super::{TargetKey, TreeSnapshot};

pub(super) fn strip_doctest_line_number(rest: &str) -> String {
    let rest = rest
        .strip_suffix(" - compile")
        .or_else(|| rest.strip_suffix(" - compile fail"))
        .unwrap_or(rest);
    if let Some((prefix, tail)) = rest.rsplit_once(" (line ")
        && tail.ends_with(')')
        && tail[..tail.len() - 1].bytes().all(|b| b.is_ascii_digit())
    {
        return prefix.trim().to_owned();
    }
    if let Some(tail) = rest.strip_prefix("(line ")
        && tail.ends_with(')')
        && tail[..tail.len() - 1].bytes().all(|b| b.is_ascii_digit())
    {
        return String::new();
    }
    rest.trim().to_owned()
}

/// Normalize a doctest identity into the shared display key used to match
/// `cargo test --doc -- --list` against live `cargo test --doc` execution lines.
pub fn doctest_display_key(rel_file: &str, item: &str) -> String {
    let file = normalize_slash_path(rel_file);
    let item = item.trim();
    if item.is_empty() {
        format!("doc:{file}")
    } else {
        format!("doc:{file} - {item}")
    }
}

/// Lexically normalize a forward-slash relative path (collapsing `.` and `..`
/// without consulting the filesystem or following symlinks).
pub fn normalize_slash_path(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in normalized.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if !parts.is_empty() && parts.last() != Some(&"..") {
                    parts.pop();
                } else {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

pub(super) fn collect_build_script_inputs(
    msg: &serde_json::Value,
    pkg_dirs: &BTreeMap<String, PathBuf>,
    canonical_root: &Path,
    snap: &mut TreeSnapshot,
) {
    let Some(out_dir) = msg.get("out_dir").and_then(|v| v.as_str()) else {
        return;
    };
    let Some(parent) = Path::new(out_dir).parent() else {
        return;
    };
    let output_file = [parent.join("run/stdout"), parent.join("output")]
        .into_iter()
        .find(|p| p.is_file());
    let Some(output_file) = output_file else {
        return;
    };
    let Ok(content) = std::fs::read_to_string(output_file) else {
        return;
    };
    let pkg_dir = msg
        .get("package_id")
        .and_then(|v| v.as_str())
        .and_then(|id| pkg_dirs.get(id))
        .map(PathBuf::as_path)
        .unwrap_or(canonical_root);
    for line in content.lines() {
        let raw = line
            .strip_prefix("cargo::rerun-if-changed=")
            .or_else(|| line.strip_prefix("cargo:rerun-if-changed="));
        let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let candidate = Path::new(raw);
        let full = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            pkg_dir.join(candidate)
        };
        // Record both the lexical path (preserving tracked symlinks) and the
        // canonical resolved path (including repository root `""` for `.`).
        if let Some(lex_rel) = lexical_to_rel(&full, canonical_root) {
            if full.is_dir() {
                snap.prod_input_dirs.insert(lex_rel);
            } else {
                snap.prod_inputs.insert(lex_rel);
            }
        }
        if let Ok(canon) = std::fs::canonicalize(&full)
            && let Ok(rel) = canon.strip_prefix(canonical_root)
        {
            let rel_str = path_to_slash(rel);
            if canon.is_dir() {
                snap.prod_input_dirs.insert(rel_str);
            } else {
                snap.prod_inputs.insert(rel_str);
            }
        }
    }
}

pub(super) fn artifact_target_key(
    msg: &serde_json::Value,
    canonical_root: &Path,
) -> Option<TargetKey> {
    let manifest = msg.get("manifest_path")?.as_str()?;
    let manifest_rel = canonicalize_to_rel(manifest, canonical_root, canonical_root)?;
    let name = msg.pointer("/target/name")?.as_str()?.to_owned();
    let mut kind: Vec<String> = msg
        .pointer("/target/kind")?
        .as_array()?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    kind.sort();
    Some(TargetKey {
        manifest_rel,
        kind,
        name,
    })
}

pub(super) fn artifact_dep_files(msg: &serde_json::Value) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    let is_custom_build = msg
        .pointer("/target/kind")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| arr.iter().any(|k| k.as_str() == Some("custom-build")));
    if let Some(files) = msg.get("filenames").and_then(|v| v.as_array()) {
        for f in files.iter().filter_map(|v| v.as_str()) {
            let p = Path::new(f);
            if let Some(d) = sibling_with_ext(p, "d") {
                found.insert(d);
            }
            if is_custom_build
                && let Some(parent) = p.parent()
                && let Ok(entries) = std::fs::read_dir(parent)
            {
                for entry in entries.flatten() {
                    if entry.path().extension().and_then(|e| e.to_str()) == Some("d") {
                        found.insert(entry.path());
                    }
                }
            }
        }
    }
    found.into_iter().collect()
}

pub(super) fn artifact_mir_file(msg: &serde_json::Value) -> Option<PathBuf> {
    let files = msg.get("filenames")?.as_array()?;
    for f in files.iter().filter_map(|v| v.as_str()) {
        if let Some(mir) = sibling_with_ext(Path::new(f), "mir") {
            return Some(mir);
        }
    }
    None
}

fn sibling_with_ext(artifact: &Path, ext: &str) -> Option<PathBuf> {
    let parent = artifact.parent()?;
    let file_name = artifact.file_name()?.to_str()?;
    let stem = file_name
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(file_name);
    let direct = parent.join(format!("{stem}.{ext}"));
    if direct.is_file() {
        return Some(direct);
    }
    if let Some(stripped) = stem.strip_prefix("lib") {
        let no_lib = parent.join(format!("{stripped}.{ext}"));
        if no_lib.is_file() {
            return Some(no_lib);
        }
    }
    None
}

/// Parse a rustc `.d` dep-info file, retaining BOTH lexically normalized paths
/// (so tracked symlinks like `tests/data -> ../a` stay recorded at their
/// symlink path) AND canonicalized target paths.
pub(super) fn parse_dep_info(
    dep_file: &Path,
    ws_root: &Path,
    canonical_root: &Path,
) -> Vec<String> {
    let Ok(content) = std::fs::read_to_string(dep_file) else {
        return vec![];
    };
    let mut deps = BTreeSet::new();
    for line in content.lines() {
        let Some((_, rhs)) = line.split_once(": ") else {
            continue;
        };
        for raw in split_dep_tokens(rhs) {
            let candidate = Path::new(&raw);
            let full = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                ws_root.join(candidate)
            };
            if let Some(lex) = lexical_to_rel(&full, canonical_root)
                && !lex.is_empty()
            {
                deps.insert(lex);
            }
            if let Some(rel) = canonicalize_to_rel(&raw, ws_root, canonical_root)
                && !rel.is_empty()
            {
                deps.insert(rel);
            }
        }
    }
    deps.into_iter().collect()
}

fn split_dep_tokens(rhs: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut chars = rhs.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&' ') {
            chars.next();
            cur.push(' ');
        } else if c.is_ascii_whitespace() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

pub(super) fn lexical_to_rel(full: &Path, canonical_root: &Path) -> Option<String> {
    let mut normalized = PathBuf::new();
    for comp in full.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let rel = normalized.strip_prefix(canonical_root).ok()?;
    Some(path_to_slash(rel))
}

pub(super) fn canonicalize_to_rel(
    raw: &str,
    base_dir: &Path,
    canonical_root: &Path,
) -> Option<String> {
    let candidate = Path::new(raw);
    let full = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base_dir.join(candidate)
    };
    let canon = std::fs::canonicalize(full).ok()?;
    let rel = canon.strip_prefix(canonical_root).ok()?;
    Some(path_to_slash(rel))
}

pub(super) fn path_to_slash(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// Parse `cargo test --no-run -v` stderr to find every `-C extra-filename=<suffix>`
/// compiled with `--test` (libtest harness enabled). Custom harnesses pass
/// `--cfg test` without `--test`.
pub(super) fn parse_libtest_extra_filenames(stderr: &str) -> BTreeSet<String> {
    let mut suffixes = BTreeSet::new();
    for line in stderr.lines() {
        let Some(start) = line.find("Running `") else {
            continue;
        };
        let rest = &line[start + "Running `".len()..];
        let cmd_str = rest.strip_suffix('`').unwrap_or(rest);
        let tokens: Vec<&str> = cmd_str.split_whitespace().collect();
        if !tokens.contains(&"--test") {
            continue;
        }
        for window in tokens.windows(2) {
            if window[0] == "-C"
                && let Some(val) = window[1].strip_prefix("extra-filename=")
            {
                suffixes.insert(val.to_owned());
            }
        }
        for tok in &tokens {
            if let Some(val) = tok.strip_prefix("-Cextra-filename=") {
                suffixes.insert(val.to_owned());
            }
        }
    }
    suffixes
}

pub(super) fn extra_filename_suffix(exe: &Path) -> Option<String> {
    let stem = exe.file_stem()?.to_str()?;
    let idx = stem.rfind('-')?;
    Some(stem[idx..].to_owned())
}

/// Run `<exe> --list` (and optionally `--ignored`) to collect exact test names
/// and validate libtest's summary footer.
pub(super) fn list_libtest_executable(
    exe: &Path,
    pkg_dir: &Path,
    ignored_only: bool,
) -> Result<Vec<String>> {
    let mut cmd = Command::new(exe);
    cmd.arg("--list");
    if ignored_only {
        cmd.arg("--ignored");
    }
    let out = cmd
        .current_dir(pkg_dir)
        .env_remove("GITHUB_OUTPUT")
        .env_remove("GITHUB_ENV")
        .env_remove("GITHUB_PATH")
        .env_remove("GITHUB_STEP_SUMMARY")
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "test binary `{}` failed under `--list`: {}",
            exe.display(),
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut tests = Vec::new();
    let mut benches = 0usize;
    let mut summary: Option<(usize, usize)> = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(name) = trimmed.strip_suffix(": test") {
            tests.push(name.to_owned());
        } else if trimmed.ends_with(": benchmark") {
            benches += 1;
        } else if let Some(parsed) = parse_libtest_list_summary(trimmed) {
            summary = Some(parsed);
        }
    }
    match summary {
        Some((t_count, b_count)) if t_count == tests.len() && b_count == benches => Ok(tests),
        _ => Err(format!(
            "test binary `{}` did not emit a valid libtest `--list` summary",
            exe.display()
        )
        .into()),
    }
}

fn parse_libtest_list_summary(line: &str) -> Option<(usize, usize)> {
    let (left, right) = line.split_once(", ")?;
    let mut lw = left.split_whitespace();
    let t_count: usize = lw.next()?.parse().ok()?;
    let t_word = lw.next()?;
    if !matches!(t_word, "test" | "tests") || lw.next().is_some() {
        return None;
    }
    let mut rw = right.split_whitespace();
    let b_count: usize = rw.next()?.parse().ok()?;
    let b_word = rw.next()?;
    if !matches!(b_word, "benchmark" | "benchmarks") || rw.next().is_some() {
        return None;
    }
    Some((t_count, b_count))
}

/// Filter strictly to compiler-generated test-harness entry plumbing (`fn main()`
/// returning `()` or `ExitCode` and its `main::promoted[...]` test-array
/// constant), never excluding user modules such as `mod main { #[test] fn check() }`.
pub(super) fn is_harness_plumbing(sym: &str) -> bool {
    sym.starts_with("fn main()")
        || sym.starts_with("const main::promoted[")
        || sym.starts_with("static main::promoted[")
}

/// Parse top-level symbolic MIR item blocks (`fn`, `const`, `static`) and
/// normalize source line/column numbers so production-only edits that shift
/// line numbers above untouched inline tests produce identical MIR signatures.
pub(super) fn parse_mir_blocks(txt: &str) -> BTreeMap<String, String> {
    let mut blocks = BTreeMap::new();
    let mut cur_key: Option<String> = None;
    let mut cur_lines: Vec<String> = Vec::new();
    for line in txt.lines() {
        if cur_key.is_none() {
            if (line.starts_with("fn ")
                || line.starts_with("const ")
                || line.starts_with("static "))
                && let Some(header) = line.strip_suffix('{')
            {
                let key = normalize_mir_line(header.trim());
                cur_lines.clear();
                cur_lines.push(key.clone());
                cur_key = Some(key);
            }
        } else {
            cur_lines.push(normalize_mir_line(line));
            if line == "}"
                && let Some(key) = cur_key.take()
            {
                blocks.insert(key, cur_lines.join("\n"));
            }
        }
    }
    blocks
}

fn normalize_mir_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let matched_span = [
            "start_line: const ",
            "start_col: const ",
            "end_line: const ",
            "end_col: const ",
        ]
        .iter()
        .find(|&&prefix| line[i..].starts_with(prefix));
        if let Some(&prefix) = matched_span {
            out.push_str(prefix);
            i += prefix.len();
            let num_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i > num_start && line[i..].starts_with("_usize") {
                out.push_str("N_usize");
                i += "_usize".len();
            } else {
                out.push_str(&line[num_start..i]);
            }
            continue;
        }
        let matched_loc = ["closure@", "coroutine@"]
            .iter()
            .find(|&&prefix| line[i..].starts_with(prefix));
        if let Some(&prefix) = matched_loc {
            out.push_str(prefix);
            i += prefix.len();
            while i < bytes.len() && bytes[i] != b'}' {
                i += 1;
            }
            out.push_str("LOC");
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}
