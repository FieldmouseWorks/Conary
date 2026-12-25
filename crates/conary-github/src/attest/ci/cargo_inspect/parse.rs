//! Parsing helpers for Cargo JSON artifacts, rustc `.d` dep-info files,
//! `build.rs` `rerun-if-changed` directives & outputs, libtest `--list` output,
//! and stable `rustc --emit=mir` blocks.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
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
    target_dir: &Path,
    snap: &mut TreeSnapshot,
) {
    let Some(out_dir) = msg.get("out_dir").and_then(|v| v.as_str()) else {
        return;
    };
    let pkg_dir = msg
        .get("package_id")
        .and_then(|v| v.as_str())
        .and_then(|id| pkg_dirs.get(id))
        .map(PathBuf::as_path);
    // Only packages whose manifest lives inside this repository can read repo files.
    let Some(pkg_dir) = pkg_dir else {
        return;
    };
    let Ok(pkg_canon) = std::fs::canonicalize(pkg_dir) else {
        return;
    };
    let Ok(pkg_rel_path) = pkg_canon.strip_prefix(canonical_root) else {
        return;
    };
    let pkg_dir_rel = path_to_slash(pkg_rel_path);

    // Record the package's Cargo.toml as a production input (covers in-repo
    // path dependencies under `tests/` whose version/metadata affects builds).
    record_path_and_symlink_prefixes(
        &pkg_dir.join("Cargo.toml"),
        canonical_root,
        &mut snap.prod_inputs,
    );

    // Record normalized build-script outputs (env, cfgs, link directives, and
    // generated OUT_DIR files) so any undeclared file read in `build.rs` that
    // changes outputs between `base` and `negative` (or test-only `head`) is
    // caught immediately even when `rerun-if-changed` omitted that file.
    record_build_script_output(
        &pkg_dir_rel,
        msg,
        Path::new(out_dir),
        canonical_root,
        target_dir,
        snap,
    );

    let Some(parent) = Path::new(out_dir).parent() else {
        snap.prod_input_dirs.insert(pkg_dir_rel);
        return;
    };
    let output_file = [parent.join("run/stdout"), parent.join("output")]
        .into_iter()
        .find(|p| p.is_file());
    let Some(output_file) = output_file else {
        // Cannot read build script output: Cargo's default watches the entire package.
        snap.prod_input_dirs.insert(pkg_dir_rel);
        return;
    };
    let Ok(content) = std::fs::read_to_string(output_file) else {
        snap.prod_input_dirs.insert(pkg_dir_rel);
        return;
    };

    let mut saw_rerun_if_changed = false;
    for line in content.lines() {
        let raw = line
            .strip_prefix("cargo::rerun-if-changed=")
            .or_else(|| line.strip_prefix("cargo:rerun-if-changed="));
        let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        saw_rerun_if_changed = true;
        let candidate = Path::new(raw);
        let full = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            pkg_dir.join(candidate)
        };
        let mut tracked = BTreeSet::new();
        record_path_and_symlink_prefixes(&full, canonical_root, &mut tracked);
        for rel in tracked {
            let probe = canonical_root.join(&rel);
            if probe.is_dir()
                && !std::fs::symlink_metadata(&probe).is_ok_and(|m| m.file_type().is_symlink())
            {
                snap.prod_input_dirs.insert(rel);
            } else {
                snap.prod_inputs.insert(rel);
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
    // By Cargo's own rule, a build script that emits no `rerun-if-changed`
    // directive depends on every file in its package directory.
    if !saw_rerun_if_changed {
        snap.prod_input_dirs.insert(pkg_dir_rel);
    }
}

fn normalize_temp_paths(s: &str, canonical_root: &Path, target_dir: &Path) -> String {
    let root_s = canonical_root.to_string_lossy();
    let tgt_s = target_dir.to_string_lossy();
    let mut out = s.to_owned();
    if !tgt_s.is_empty() {
        out = out.replace(tgt_s.as_ref(), "<TARGET>");
    }
    if !root_s.is_empty() {
        out = out.replace(root_s.as_ref(), "<REPO>");
    }
    out
}

fn record_build_script_output(
    pkg_dir_rel: &str,
    msg: &serde_json::Value,
    out_dir: &Path,
    canonical_root: &Path,
    target_dir: &Path,
    snap: &mut TreeSnapshot,
) {
    let norm = |s: &str| normalize_temp_paths(s, canonical_root, target_dir);
    let str_vec = |field: &str| -> Vec<String> {
        msg.get(field)
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(norm))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let env_pairs: Vec<(String, String)> = msg
        .get("env")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|pair| {
                    let a = pair.as_array()?;
                    Some((norm(a.first()?.as_str()?), norm(a.get(1)?.as_str()?)))
                })
                .collect()
        })
        .unwrap_or_default();

    let mut out_files = BTreeMap::new();
    collect_out_dir_hashes(out_dir, out_dir, canonical_root, target_dir, &mut out_files);

    let summary = serde_json::json!({
        "cfgs": str_vec("cfgs"),
        "env": env_pairs,
        "linked_libs": str_vec("linked_libs"),
        "linked_paths": str_vec("linked_paths"),
        "out_files": out_files,
    })
    .to_string();
    snap.build_script_outputs
        .insert(pkg_dir_rel.to_owned(), summary);
}

fn collect_out_dir_hashes(
    root: &Path,
    dir: &Path,
    canonical_root: &Path,
    target_dir: &Path,
    out: &mut BTreeMap<String, String>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_dir() {
            collect_out_dir_hashes(root, &p, canonical_root, target_dir, out);
        } else if meta.file_type().is_file()
            && let Ok(rel) = p.strip_prefix(root)
            && let Ok(bytes) = std::fs::read(&p)
        {
            let hash = if let Ok(text) = std::str::from_utf8(&bytes) {
                let normalized = normalize_temp_paths(text, canonical_root, target_dir);
                blake3::hash(normalized.as_bytes()).to_hex().to_string()
            } else {
                blake3::hash(&bytes).to_hex().to_string()
            };
            out.insert(path_to_slash(rel), hash);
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

pub(super) fn artifact_src_rel(msg: &serde_json::Value, base_root: &Path) -> Option<String> {
    let src = msg.pointer("/target/src_path")?.as_str()?;
    lexical_to_rel(Path::new(src), base_root)
        .or_else(|| canonicalize_to_rel(src, base_root, base_root))
}

pub(super) fn artifact_src_canon_rel(msg: &serde_json::Value, base_root: &Path) -> Option<String> {
    let src = msg.pointer("/target/src_path")?.as_str()?;
    canonicalize_to_rel(src, base_root, base_root)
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

/// Parse a rustc `.d` dep-info file, retaining the lexically normalized path,
/// every intermediate tracked symlink traversed along the raw un-normalized
/// path (including `../tests/link/../num`), and the canonical target.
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
            record_path_and_symlink_prefixes(&full, canonical_root, &mut deps);
            if let Some(rel) = canonicalize_to_rel(&raw, ws_root, canonical_root)
                && !rel.is_empty()
            {
                deps.insert(rel);
            }
        }
    }
    deps.into_iter().collect()
}

/// Walk `full` component-by-component WITHOUT lexically collapsing `..` first,
/// so intermediate symlinks followed by `..` (e.g. `src/../tests/link/../num`)
/// are expanded in exact OS resolution order and every tracked symlink inside
/// `canonical_root` is recorded in `out`.
pub(super) fn record_path_and_symlink_prefixes(
    full: &Path,
    canonical_root: &Path,
    out: &mut BTreeSet<String>,
) {
    if let Some(lex_rel) = lexical_to_rel(full, canonical_root) {
        out.insert(lex_rel);
    }

    let mut pending: VecDeque<OsString> = VecDeque::new();
    let mut cur = PathBuf::new();
    for comp in full.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => pending.push_back(OsString::from("..")),
            Component::Normal(seg) => pending.push_back(seg.to_os_string()),
        }
    }

    let mut hops = 0usize;
    while let Some(seg) = pending.pop_front() {
        if seg == "." || seg.is_empty() {
            continue;
        }
        if seg == ".." {
            cur.pop();
            continue;
        }
        cur.push(&seg);
        if let Ok(meta) = std::fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            if let Ok(rel) = cur.strip_prefix(canonical_root) {
                let rel_s = path_to_slash(rel);
                if !rel_s.is_empty() {
                    out.insert(rel_s);
                }
            }
            hops += 1;
            if hops > 40 {
                return;
            }
            if let Ok(target) = std::fs::read_link(&cur) {
                cur.pop();
                let mut target_parts: Vec<OsString> = Vec::new();
                if target.is_absolute() {
                    cur = PathBuf::new();
                    for c in target.components() {
                        match c {
                            Component::Prefix(p) => cur.push(p.as_os_str()),
                            Component::RootDir => cur.push(Component::RootDir.as_os_str()),
                            Component::CurDir => {}
                            Component::ParentDir => target_parts.push(OsString::from("..")),
                            Component::Normal(s) => target_parts.push(s.to_os_string()),
                        }
                    }
                } else {
                    for c in target.components() {
                        match c {
                            Component::CurDir => {}
                            Component::ParentDir => target_parts.push(OsString::from("..")),
                            Component::Normal(s) => target_parts.push(s.to_os_string()),
                            Component::Prefix(_) | Component::RootDir => {}
                        }
                    }
                }
                for part in target_parts.into_iter().rev() {
                    pending.push_front(part);
                }
            }
        }
    }

    if let Ok(rel) = cur.strip_prefix(canonical_root) {
        out.insert(path_to_slash(rel));
    }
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

/// Return true for raw `rustc` constant-evaluation byte-dump blocks such as
/// `alloc6 (static: ..., size: ..., align: ...) {`, whose numeric allocation IDs
/// and raw `TestDesc` line-number bytes shift on unrelated edits.
fn is_alloc_block(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("alloc") else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && rest[digits..].starts_with(" (")
}

/// Parse all top-level symbolic MIR item blocks (`fn`, `const`, `static`, and
/// anonymous inline-const blocks like `checks::{constant#0}: u8 =`), skipping
/// only raw `alloc<N> (` byte dumps, normalizing tempdir paths, and restricting
/// `start_line`/`start_col`/`end_line`/`end_col` normalization strictly to
/// compiler-generated `TestDescAndFn` metadata blocks.
pub(super) fn parse_mir_blocks(
    txt: &str,
    canonical_root: &Path,
    target_dir: &Path,
) -> BTreeMap<String, String> {
    let mut blocks = BTreeMap::new();
    let mut cur_key: Option<String> = None;
    let mut is_test_desc_block = false;
    let mut cur_lines: Vec<String> = Vec::new();
    for raw_line in txt.lines() {
        let line = normalize_temp_paths(raw_line, canonical_root, target_dir);
        if cur_key.is_none() {
            if !line.starts_with(' ')
                && !line.starts_with('}')
                && !line.starts_with("//")
                && !is_alloc_block(&line)
                && let Some(header) = line.strip_suffix('{')
            {
                let trimmed_hdr = header.trim();
                is_test_desc_block = trimmed_hdr.contains(": TestDescAndFn =")
                    || trimmed_hdr.contains(": test::TestDescAndFn =");
                let key = normalize_mir_line(trimmed_hdr, false);
                cur_lines.clear();
                cur_lines.push(key.clone());
                cur_key = Some(key);
            }
        } else {
            let norm_spans = is_test_desc_block && line.contains("TestDesc {");
            cur_lines.push(normalize_mir_line(&line, norm_spans));
            if line == "}"
                && let Some(key) = cur_key.take()
            {
                blocks.insert(key, cur_lines.join("\n"));
                is_test_desc_block = false;
            }
        }
    }
    blocks
}

/// Normalize compiler-emitted line/column metadata (`{closure@file:line:col}` /
/// `{coroutine@file:line:col}`, and `TestDesc` span fields ONLY when
/// `normalize_test_desc_spans` is true) while preserving string literals verbatim.
fn normalize_mir_line(line: &str, normalize_test_desc_spans: bool) -> String {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        if in_str {
            let b = bytes[i];
            if b == b'\\' && i + 1 < bytes.len() {
                out.push('\\');
                let ch = line[i + 1..].chars().next().unwrap();
                out.push(ch);
                i += 1 + ch.len_utf8();
                continue;
            }
            if b == b'"' {
                in_str = false;
                out.push('"');
                i += 1;
                continue;
            }
            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            out.push('"');
            i += 1;
            continue;
        }
        if normalize_test_desc_spans {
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
        }
        let matched_loc = ["{closure@", "{coroutine@"]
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

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct MirLogKey {
    pub(crate) manifest_rel: String,
    pub(crate) bin_name: String,
    pub(crate) crate_name: String,
    pub(crate) is_test: bool,
    pub(crate) crate_types: Vec<String>,
    pub(crate) src_rel: String,
}

/// Read and strictly validate `MIR|<manifest_dir>|<bin_name>|<crate>|<is_test>|<crate_types>|<src_file>|<out_dir>|<mir_path>`
/// entries recorded by `mir-wrap.sh`. Rejects malformed records, non-`.mir`
/// paths, paths outside `expected_target_dir`, missing `.d` dep-info siblings,
/// and duplicate `(key, out_dir)` entries so binary/example `.mir` lookup fails
/// closed.
pub(crate) fn read_mir_log(
    path: &Path,
    ws_root: &Path,
    canonical_root: &Path,
    expected_target_dir: &Path,
) -> Result<BTreeMap<MirLogKey, Vec<PathBuf>>> {
    let mut out: BTreeMap<MirLogKey, Vec<PathBuf>> = BTreeMap::new();
    let mut seen_out_dirs: BTreeSet<(MirLogKey, PathBuf)> = BTreeSet::new();
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e.into()),
    };
    let canon_target_dir = std::fs::canonicalize(expected_target_dir).ok();
    for line in text.lines() {
        let Some(rest) = line.trim_end_matches('\r').strip_prefix("MIR|") else {
            continue;
        };
        let parts: Vec<&str> = rest.split('|').collect();
        if parts.len() != 8 {
            return Err(format!(
                "malformed MIR log entry (expected 8 fields, got {}): `{line}`",
                parts.len()
            )
            .into());
        }
        let manifest_dir = parts[0];
        let bin_name = parts[1];
        let crate_name = parts[2];
        let is_test = match parts[3] {
            "0" => false,
            "1" => true,
            other => {
                return Err(
                    format!("malformed MIR log test flag `{other}` for `{crate_name}`").into(),
                );
            }
        };
        let mut crate_types: Vec<String> = parts[4]
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        crate_types.sort();
        crate_types.dedup();
        let raw_src = parts[5];
        let raw_out_dir = parts[6];
        let raw_mir_path = parts[7];

        if manifest_dir.is_empty()
            || crate_name.is_empty()
            || crate_name.contains('/')
            || crate_name.contains('\\')
            || crate_name.contains("..")
            || raw_src.is_empty()
            || raw_out_dir.is_empty()
            || raw_mir_path.is_empty()
        {
            return Err(format!("malformed MIR log record fields in `{line}`").into());
        }
        let manifest_abs = Path::new(manifest_dir).join("Cargo.toml");
        let manifest_rel =
            canonicalize_to_rel(&manifest_abs.to_string_lossy(), ws_root, canonical_root)
                .ok_or_else(|| {
                    format!("MIR log manifest `{manifest_dir}` is outside workspace root")
                })?;
        let src_full = if Path::new(raw_src).is_absolute() {
            PathBuf::from(raw_src)
        } else {
            ws_root.join(raw_src)
        };
        let src_rel = lexical_to_rel(&src_full, canonical_root)
            .or_else(|| canonicalize_to_rel(raw_src, ws_root, canonical_root))
            .ok_or_else(|| format!("MIR log source `{raw_src}` is outside workspace root"))?;

        let canon_target = canon_target_dir
            .as_ref()
            .ok_or("expected Cargo target directory does not exist for MIR log validation")?;
        if !std::fs::symlink_metadata(raw_out_dir).is_ok_and(|m| m.file_type().is_dir()) {
            return Err(
                format!("MIR log out_dir `{raw_out_dir}` is not a regular directory").into(),
            );
        }
        let canon_out_dir = std::fs::canonicalize(raw_out_dir).map_err(|e| {
            format!("MIR log out_dir `{raw_out_dir}` could not be canonicalized: {e}")
        })?;
        if !canon_out_dir.is_dir() || !canon_out_dir.starts_with(canon_target) {
            return Err(format!(
                "MIR log out_dir `{}` escapes target directory `{}`",
                canon_out_dir.display(),
                canon_target.display()
            )
            .into());
        }
        if !std::fs::symlink_metadata(raw_mir_path).is_ok_and(|m| m.file_type().is_file()) {
            return Err(format!("MIR log path `{raw_mir_path}` is not a regular file").into());
        }
        let canon_mir = std::fs::canonicalize(raw_mir_path).map_err(|e| {
            format!("MIR log path `{raw_mir_path}` could not be canonicalized: {e}")
        })?;
        if !canon_mir.is_file()
            || canon_mir.extension().and_then(|e| e.to_str()) != Some("mir")
            || canon_mir.parent() != Some(canon_out_dir.as_path())
            || !canon_mir.starts_with(canon_target)
        {
            return Err(format!(
                "MIR log path `{}` is not a valid `.mir` file inside `{}`",
                canon_mir.display(),
                canon_out_dir.display()
            )
            .into());
        }
        let stem = canon_mir
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or("MIR log path has non-UTF-8 stem")?;
        if stem != crate_name && !stem.starts_with(&format!("{crate_name}-")) {
            return Err(format!(
                "MIR log file `{}` does not match crate `{crate_name}`",
                canon_mir.display()
            )
            .into());
        }
        let dep_path = canon_mir.with_extension("d");
        if !std::fs::symlink_metadata(&dep_path).is_ok_and(|m| m.file_type().is_file()) {
            return Err(format!(
                "MIR log file `{}` lacks a regular compiler `.d` sibling",
                canon_mir.display()
            )
            .into());
        }
        let dep_entries = parse_dep_info(&dep_path, ws_root, canonical_root);
        if !dep_entries.iter().any(|p| p == &src_rel) {
            return Err(format!(
                "MIR log `.d` sibling `{}` does not record source `{src_rel}`",
                dep_path.display()
            )
            .into());
        }

        let key = MirLogKey {
            manifest_rel,
            bin_name: bin_name.to_owned(),
            crate_name: crate_name.to_owned(),
            is_test,
            crate_types,
            src_rel,
        };
        if !seen_out_dirs.insert((key.clone(), canon_out_dir.clone())) {
            return Err(format!(
                "ambiguous duplicate MIR log entry for `{}` in `{}`",
                key.crate_name,
                canon_out_dir.display()
            )
            .into());
        }
        out.entry(key).or_default().push(canon_mir);
    }
    Ok(out)
}
