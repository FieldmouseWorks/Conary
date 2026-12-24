//! Cargo manifest (`Cargo.toml`), `.cargo/config*` (including transitive
//! `include = [...]` files), and build-script inspection for negative-run
//! planning.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use super::toml::{TomlValue, parse_toml};
use super::{Result, git_bytes, inline, removal, tree};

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

/// Extract any Cargo package/lib names or dependency keys/packages that shadow
/// rustc's inert tool namespaces (`clippy`, `rustfmt`, `rust_analyzer`,
/// `diagnostic`) in the extern prelude.
pub(super) fn extract_cargo_tool_deps(src: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(root) = parse_toml(src) else {
        return out;
    };
    let mut record = |raw: &str| {
        let norm = raw.replace('-', "_");
        if matches!(
            norm.as_str(),
            "clippy" | "rustfmt" | "rust_analyzer" | "diagnostic" | "core" | "std"
        ) {
            out.insert(norm);
        }
    };
    for pkg_key in ["package", "project", "lib"] {
        if let Some(TomlValue::Table(tbl)) = root.get(pkg_key)
            && let Some(TomlValue::Str(name)) = tbl.get("name")
        {
            record(name);
        }
    }
    let mut scan_dep_table = |val: &TomlValue| {
        if let TomlValue::Table(deps) = val {
            for (k, v) in deps {
                record(k);
                if let TomlValue::Table(dep_tbl) = v
                    && let Some(TomlValue::Str(pkg)) = dep_tbl.get("package")
                {
                    record(pkg);
                }
            }
        }
    };
    for key in [
        "dependencies",
        "dev-dependencies",
        "dev_dependencies",
        "build-dependencies",
        "build_dependencies",
    ] {
        if let Some(v) = root.get(key) {
            scan_dep_table(v);
        }
    }
    if let Some(TomlValue::Table(ws)) = root.get("workspace")
        && let Some(v) = ws.get("dependencies")
    {
        scan_dep_table(v);
    }
    if let Some(TomlValue::Table(targets)) = root.get("target") {
        for cfg_val in targets.values() {
            if let TomlValue::Table(cfg_tbl) = cfg_val {
                for key in [
                    "dependencies",
                    "dev-dependencies",
                    "dev_dependencies",
                    "build-dependencies",
                    "build_dependencies",
                ] {
                    if let Some(v) = cfg_tbl.get(key) {
                        scan_dep_table(v);
                    }
                }
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
enum CargoDepRef {
    Path(String),
    Workspace(String),
}

struct ManifestGraph {
    is_proc_macro: bool,
    build_disabled: bool,
    explicit_build_scripts: Vec<String>,
    target_paths: Vec<String>,
    workspace_path_deps: BTreeMap<String, String>,
    patch_path_deps: Vec<String>,
    normal_deps: Vec<CargoDepRef>,
    build_deps: Vec<CargoDepRef>,
    parse_ok: bool,
}

/// Extract production Cargo target paths (`[lib]`, `[[bin]]`, `[[example]]`)
/// declared in a `Cargo.toml` so files matching `is_test_path` (like
/// `[lib] path = "src/tests.rs"`) are still analyzed as production sources.
pub(super) fn extract_cargo_prod_targets(src: &str) -> Vec<String> {
    let Ok(root) = parse_toml(src) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(lib) = root.get("lib") {
        collect_table_path(lib, &mut out);
    }
    for key in ["bin", "example"] {
        if let Some(val) = root.get(key) {
            collect_table_path(val, &mut out);
        }
    }
    out
}

/// Inspect a `Cargo.toml` for `[lib] proc-macro = true` (or `proc_macro = true`).
pub(super) fn is_cargo_proc_macro(src: &str) -> bool {
    let Ok(root) = parse_toml(src) else {
        return false;
    };
    matches!(
        root.get("lib"),
        Some(TomlValue::Table(lib))
            if matches!(lib.get("proc-macro"), Some(TomlValue::Scalar(s)) if s == "true")
                || matches!(lib.get("proc_macro"), Some(TomlValue::Scalar(s)) if s == "true")
    )
}

fn extract_manifest_graph(src: &str, manifest_dir: &str) -> ManifestGraph {
    let Ok(root) = parse_toml(src) else {
        return ManifestGraph {
            is_proc_macro: false,
            build_disabled: false,
            explicit_build_scripts: Vec::new(),
            target_paths: Vec::new(),
            workspace_path_deps: BTreeMap::new(),
            patch_path_deps: Vec::new(),
            normal_deps: Vec::new(),
            build_deps: Vec::new(),
            parse_ok: false,
        };
    };
    let is_proc_macro = matches!(
        root.get("lib"),
        Some(TomlValue::Table(lib))
            if matches!(lib.get("proc-macro"), Some(TomlValue::Scalar(s)) if s == "true")
                || matches!(lib.get("proc_macro"), Some(TomlValue::Scalar(s)) if s == "true")
    );
    let mut build_disabled = false;
    let mut explicit_build_scripts = Vec::new();
    let mut target_paths = Vec::new();
    for pkg_key in ["package", "project"] {
        if let Some(TomlValue::Table(pkg)) = root.get(pkg_key) {
            match pkg.get("build") {
                Some(TomlValue::Scalar(s)) if s == "false" => build_disabled = true,
                Some(TomlValue::Str(b)) if !b.is_empty() => {
                    explicit_build_scripts.push(b.clone());
                }
                _ => {}
            }
        }
    }
    if let Some(lib) = root.get("lib") {
        collect_table_path(lib, &mut target_paths);
    }
    for key in ["bin", "example"] {
        if let Some(val) = root.get(key) {
            collect_table_path(val, &mut target_paths);
        }
    }
    let mut workspace_path_deps = BTreeMap::new();
    if let Some(TomlValue::Table(ws)) = root.get("workspace")
        && let Some(TomlValue::Table(ws_deps)) = ws.get("dependencies")
    {
        for (k, v) in ws_deps {
            if let TomlValue::Table(tbl) = v
                && let Some(TomlValue::Str(p)) = tbl.get("path")
                && !p.is_empty()
            {
                let raw = if manifest_dir.is_empty() {
                    p.clone()
                } else {
                    format!("{manifest_dir}/{p}")
                };
                workspace_path_deps.insert(k.clone(), raw);
            }
        }
    }
    let mut patch_path_deps = Vec::new();
    if let Some(TomlValue::Table(patches)) = root.get("patch") {
        for source_tbl in patches.values() {
            if let TomlValue::Table(deps) = source_tbl {
                for v in deps.values() {
                    if let TomlValue::Table(tbl) = v
                        && let Some(TomlValue::Str(p)) = tbl.get("path")
                        && !p.is_empty()
                    {
                        patch_path_deps.push(p.clone());
                    }
                }
            }
        }
    }
    let collect_deps = |val: &TomlValue, out: &mut Vec<CargoDepRef>| {
        if let TomlValue::Table(deps) = val {
            for (k, v) in deps {
                if let TomlValue::Table(tbl) = v {
                    if let Some(TomlValue::Str(p)) = tbl.get("path")
                        && !p.is_empty()
                    {
                        out.push(CargoDepRef::Path(p.clone()));
                    } else if matches!(
                        tbl.get("workspace"),
                        Some(TomlValue::Scalar(s)) if s == "true"
                    ) {
                        out.push(CargoDepRef::Workspace(k.clone()));
                    }
                }
            }
        }
    };
    let mut normal_deps = Vec::new();
    let mut build_deps = Vec::new();
    if let Some(v) = root.get("dependencies") {
        collect_deps(v, &mut normal_deps);
    }
    for key in ["build-dependencies", "build_dependencies"] {
        if let Some(v) = root.get(key) {
            collect_deps(v, &mut build_deps);
        }
    }
    if let Some(TomlValue::Table(targets)) = root.get("target") {
        for cfg_val in targets.values() {
            if let TomlValue::Table(cfg_tbl) = cfg_val {
                if let Some(v) = cfg_tbl.get("dependencies") {
                    collect_deps(v, &mut normal_deps);
                }
                for key in ["build-dependencies", "build_dependencies"] {
                    if let Some(v) = cfg_tbl.get(key) {
                        collect_deps(v, &mut build_deps);
                    }
                }
            }
        }
    }
    ManifestGraph {
        is_proc_macro,
        build_disabled,
        explicit_build_scripts,
        target_paths,
        workspace_path_deps,
        patch_path_deps,
        normal_deps,
        build_deps,
        parse_ok: true,
    }
}

fn normalize_rel_dir(base_dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if !base_dir.is_empty() {
        parts.extend(base_dir.split('/').filter(|s| !s.is_empty()));
    }
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

fn resolve_raw_crate_dir(
    raw: &str,
    rev_tree: &tree::TreeIndex,
) -> std::result::Result<Option<String>, ()> {
    let manifest_probe = if raw.is_empty() {
        "Cargo.toml".to_owned()
    } else {
        format!("{raw}/Cargo.toml")
    };
    match rev_tree.resolve(&manifest_probe) {
        Ok(Some(resolved_manifest)) => {
            let dir = resolved_manifest
                .rsplit_once('/')
                .map(|(d, _)| d.to_owned())
                .unwrap_or_default();
            Ok(Some(dir))
        }
        Ok(None) => Ok(normalize_rel_dir("", raw)),
        Err(_) => Err(()),
    }
}

fn resolve_dep_dir(
    manifest_dir: &str,
    dep: &CargoDepRef,
    manifests: &BTreeMap<String, ManifestGraph>,
    rev_tree: &tree::TreeIndex,
) -> std::result::Result<Option<String>, ()> {
    match dep {
        CargoDepRef::Path(p) => {
            let raw = if manifest_dir.is_empty() {
                p.clone()
            } else {
                format!("{manifest_dir}/{p}")
            };
            resolve_raw_crate_dir(&raw, rev_tree)
        }
        CargoDepRef::Workspace(key) => {
            let mut cur = manifest_dir;
            loop {
                if let Some(m) = manifests.get(cur)
                    && let Some(raw) = m.workspace_path_deps.get(key)
                {
                    return resolve_raw_crate_dir(raw, rev_tree);
                }
                if cur.is_empty() {
                    return Ok(None);
                }
                cur = cur.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            }
        }
    }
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

fn extract_config_includes(src: &str) -> (Vec<String>, bool) {
    let Ok(root) = parse_toml(src) else {
        return (Vec::new(), false);
    };
    let Some(inc) = root.get("include") else {
        return (Vec::new(), true);
    };
    let mut out = Vec::new();
    match inc {
        TomlValue::Str(s) => out.push(s.clone()),
        TomlValue::Array(items) => {
            for item in items {
                match item {
                    TomlValue::Str(s) => out.push(s.clone()),
                    TomlValue::Table(tbl) => match tbl.get("path") {
                        Some(TomlValue::Str(s)) => out.push(s.clone()),
                        _ => return (out, false),
                    },
                    _ => return (out, false),
                }
            }
        }
        _ => return (out, false),
    }
    (out, true)
}

/// Fail closed when a PR with production edits (and otherwise no negative run)
/// adds, modifies, or deletes `.cargo/config*` (or any transitively `include`d
/// config file), `build.rs`, any manifest-declared `[package] build = "..."`
/// script, or any transitive `mod`/`include!`/`include_str!` helper of a build
/// script, or changes `Cargo.toml` outside pure non-activating metadata/deps.
#[allow(clippy::too_many_arguments)]
pub(super) fn check_cargo_and_config_manifests(
    repo: &Path,
    base: &str,
    head: &str,
    extra_include_names: &BTreeSet<String>,
    extra_include_wrappers: &BTreeSet<String>,
    extra_data_include_names: &BTreeSet<String>,
    extra_data_wrapper_names: &BTreeSet<String>,
    proc_macro_files: &BTreeSet<String>,
    test_changes: &[removal::Change],
    all: &[removal::Change],
    has_non_test_change: bool,
) -> Result<()> {
    let CargoEntrySources {
        build_script_sources,
        code_gen_dirs,
        cargo_config_targets,
        cargo_manifest_targets,
        has_unresolved,
    } = collect_cargo_entry_sources(
        repo,
        base,
        head,
        extra_include_names,
        extra_include_wrappers,
        extra_data_include_names,
        extra_data_wrapper_names,
        proc_macro_files,
    );
    if has_unresolved && has_non_test_change {
        return Err(
            "repository contains an unparseable Cargo manifest/config, unresolvable Cargo/config symlink, or a build-script/proc-macro crate with unresolvable `include!(...)`/`#[path]`/macro/IO dependencies that can activate tests without negative verification".into(),
        );
    }
    let has_any_build_script = !build_script_sources.is_empty() || !code_gen_dirs.is_empty();
    for a in all {
        let is_cargo_config =
            is_cargo_config_path(&a.path) || cargo_config_targets.contains(a.path.as_str());
        if is_cargo_config {
            return Err(format!(
                "{}: Cargo config changes (including deletions, symlinks, and `include`d files) can activate `#[cfg]` tests without negative verification",
                a.path
            )
            .into());
        }
        let is_test_change = test_changes.iter().any(|c| c.path == a.path);
        let in_code_gen_dir = !is_test_change
            && code_gen_dirs
                .iter()
                .any(|d| d.is_empty() || a.path == *d || a.path.starts_with(&format!("{d}/")));
        let is_build_script = a.path == "build.rs"
            || a.path.ends_with("/build.rs")
            || build_script_sources.contains(a.path.as_str())
            || in_code_gen_dir;
        if is_build_script {
            return Err(format!(
                "{}: build-script, build-dependency, or proc-macro crate/helper changes can emit `cargo::rustc-cfg` or generate tests without negative verification",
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
    code_gen_dirs: BTreeSet<String>,
    cargo_config_targets: BTreeSet<String>,
    cargo_manifest_targets: BTreeSet<String>,
    has_unresolved: bool,
}

#[allow(clippy::too_many_arguments)]
fn collect_cargo_entry_sources(
    repo: &Path,
    base: &str,
    head: &str,
    extra_include_names: &BTreeSet<String>,
    extra_include_wrappers: &BTreeSet<String>,
    extra_data_include_names: &BTreeSet<String>,
    extra_data_wrapper_names: &BTreeSet<String>,
    proc_macro_files: &BTreeSet<String>,
) -> CargoEntrySources {
    let mut all_build_sources = BTreeSet::new();
    let mut all_code_gen_dirs = BTreeSet::new();
    let mut cargo_config_targets = BTreeSet::new();
    let mut cargo_manifest_targets = BTreeSet::new();
    let mut has_unresolved = false;
    for rev in [base, head] {
        let Ok(rev_tree) = tree::TreeIndex::load(repo, rev) else {
            has_unresolved = true;
            continue;
        };
        let mut seen = BTreeSet::new();
        let mut queue: VecDeque<(String, String)> = VecDeque::new();
        let mut cfg_seen = BTreeSet::new();
        let mut cfg_queue: VecDeque<(String, String)> = VecDeque::new();
        let mut manifests: BTreeMap<String, ManifestGraph> = BTreeMap::new();
        let mut implicit_build_dirs: BTreeSet<String> = BTreeSet::new();

        for rel in rev_tree.all_paths() {
            if is_cargo_config_path(rel) {
                match rev_tree.resolve_with_links(rel) {
                    Ok(Some(res)) => {
                        if cfg_seen.insert((res.logical.clone(), res.target.clone())) {
                            cfg_queue.push_back((res.logical, res.target));
                        }
                    }
                    Ok(None) => {}
                    Err(_) => has_unresolved = true,
                }
            }
            if rel == ".cargo" || rel.ends_with("/.cargo") {
                for suffix in ["config.toml", "config"] {
                    match rev_tree.resolve_with_links(&format!("{rel}/{suffix}")) {
                        Ok(Some(res)) => {
                            if cfg_seen.insert((res.logical.clone(), res.target.clone())) {
                                cfg_queue.push_back((res.logical, res.target));
                            }
                        }
                        Ok(None) => {}
                        Err(_) => has_unresolved = true,
                    }
                }
            }
            if rel == "build.rs" || rel.ends_with("/build.rs") {
                let dir = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                implicit_build_dirs.insert(dir.to_owned());
                all_build_sources.insert(rel.clone());
                match rev_tree.resolve_with_links(rel) {
                    Ok(Some(res)) => {
                        if seen.insert((res.logical.clone(), res.target.clone())) {
                            queue.push_back((res.logical, res.target));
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
                let dir = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                let graph = extract_manifest_graph(src, dir);
                if !graph.parse_ok {
                    has_unresolved = true;
                }
                for script in &graph.explicit_build_scripts {
                    let raw = if dir.is_empty() {
                        script.clone()
                    } else {
                        format!("{dir}/{script}")
                    };
                    match rev_tree.resolve_with_links(&raw) {
                        Ok(Some(res)) => {
                            if seen.insert((res.logical.clone(), res.target.clone())) {
                                queue.push_back((res.logical, res.target));
                            }
                        }
                        Ok(None) => {
                            all_build_sources.insert(raw);
                        }
                        Err(_) => has_unresolved = true,
                    }
                }
                manifests.insert(dir.to_owned(), graph);
            }
        }

        // Compute the transitive local-crate closure of all proc-macro crates,
        // all `[build-dependencies]` / `[build_dependencies]` of crates that
        // have a build script, and any `[patch.*]` local path redirects when a
        // build script or proc-macro exists (resolving both tracked symlinks
        // and `workspace = true`).
        let mut rev_code_gen_dirs: BTreeSet<String> = BTreeSet::new();
        let mut dir_queue: VecDeque<String> = VecDeque::new();
        let mut rev_has_build_or_pm =
            !implicit_build_dirs.is_empty() || !proc_macro_files.is_empty();
        for (dir, m) in &manifests {
            if m.is_proc_macro {
                rev_has_build_or_pm = true;
                if rev_code_gen_dirs.insert(dir.clone()) {
                    dir_queue.push_back(dir.clone());
                }
            }
            let has_build = !m.build_disabled
                && (!m.explicit_build_scripts.is_empty() || implicit_build_dirs.contains(dir));
            if has_build {
                rev_has_build_or_pm = true;
                for dep in &m.build_deps {
                    match resolve_dep_dir(dir, dep, &manifests, &rev_tree) {
                        Ok(Some(target_dir)) => {
                            if rev_code_gen_dirs.insert(target_dir.clone()) {
                                dir_queue.push_back(target_dir);
                            }
                        }
                        Ok(None) => {
                            if matches!(dep, CargoDepRef::Path(_)) {
                                has_unresolved = true;
                            }
                        }
                        Err(()) => has_unresolved = true,
                    }
                }
            }
        }
        if rev_has_build_or_pm {
            for (dir, m) in &manifests {
                for p in &m.patch_path_deps {
                    let raw = if dir.is_empty() {
                        p.clone()
                    } else {
                        format!("{dir}/{p}")
                    };
                    match resolve_raw_crate_dir(&raw, &rev_tree) {
                        Ok(Some(target_dir)) => {
                            if rev_code_gen_dirs.insert(target_dir.clone()) {
                                dir_queue.push_back(target_dir);
                            }
                        }
                        Ok(None) | Err(()) => has_unresolved = true,
                    }
                }
            }
        }
        while let Some(dir) = dir_queue.pop_front() {
            if let Some(m) = manifests.get(&dir) {
                for dep in m.normal_deps.iter().chain(&m.build_deps) {
                    match resolve_dep_dir(&dir, dep, &manifests, &rev_tree) {
                        Ok(Some(target_dir)) => {
                            if rev_code_gen_dirs.insert(target_dir.clone()) {
                                dir_queue.push_back(target_dir);
                            }
                        }
                        Ok(None) => {
                            if matches!(dep, CargoDepRef::Path(_)) {
                                has_unresolved = true;
                            }
                        }
                        Err(()) => has_unresolved = true,
                    }
                }
            }
        }
        for dir in &rev_code_gen_dirs {
            all_code_gen_dirs.insert(dir.clone());
            if let Some(m) = manifests.get(dir) {
                for tp in &m.target_paths {
                    let raw = if dir.is_empty() {
                        tp.clone()
                    } else {
                        format!("{dir}/{tp}")
                    };
                    match rev_tree.resolve_with_links(&raw) {
                        Ok(Some(res)) => {
                            if seen.insert((res.logical.clone(), res.target.clone())) {
                                queue.push_back((res.logical, res.target));
                            }
                        }
                        Ok(None) => {}
                        Err(_) => has_unresolved = true,
                    }
                }
            }
        }
        for rel in rev_tree.all_paths() {
            if !rel.ends_with(".rs") {
                continue;
            }
            let in_dir = rev_code_gen_dirs
                .iter()
                .any(|d| d.is_empty() || rel == d || rel.starts_with(&format!("{d}/")));
            let is_crate_test = rel.starts_with("tests/") || rel.contains("/tests/");
            if (in_dir && !is_crate_test) || proc_macro_files.contains(rel) {
                match rev_tree.resolve_with_links(rel) {
                    Ok(Some(res)) => {
                        if seen.insert((res.logical.clone(), res.target.clone())) {
                            queue.push_back((res.logical, res.target));
                        }
                    }
                    Ok(None) => {}
                    Err(_) => has_unresolved = true,
                }
            }
        }

        // Transitively follow `.cargo/config*` `include = [...]` entries.
        while let Some((logical, target)) = cfg_queue.pop_front() {
            cargo_config_targets.insert(target.clone());
            cargo_config_targets.insert(logical.clone());
            let Ok(bytes) = git_bytes(repo, &["cat-file", "blob", &format!("{rev}:{target}")])
            else {
                continue;
            };
            let Ok(src) = std::str::from_utf8(&bytes) else {
                has_unresolved = true;
                continue;
            };
            let (incs, ok) = extract_config_includes(src);
            if !ok {
                has_unresolved = true;
            }
            let base_paths: Vec<&str> = if logical == target {
                vec![target.as_str()]
            } else {
                vec![logical.as_str(), target.as_str()]
            };
            for bp in base_paths {
                let dir = bp.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                for inc in &incs {
                    let raw = if dir.is_empty() {
                        inc.clone()
                    } else {
                        format!("{dir}/{inc}")
                    };
                    match rev_tree.resolve_with_links(&raw) {
                        Ok(Some(res)) => {
                            if cfg_seen.insert((res.logical.clone(), res.target.clone())) {
                                cfg_queue.push_back((res.logical, res.target));
                            }
                        }
                        Ok(None) => {}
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
                                    match rev_tree.resolve_with_links(&cand) {
                                        Ok(Some(res)) => {
                                            if seen
                                                .insert((res.logical.clone(), res.target.clone()))
                                            {
                                                queue.push_back((res.logical, res.target));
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
                inline::extract_include_paths(src, extra_include_names, extra_include_wrappers);
            if unresolved_inc || !parse_ok {
                has_unresolved = true;
            }
            for bp in &base_paths {
                let dir = bp.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                for inc in &inc_paths {
                    let raw = if dir.is_empty() {
                        inc.clone()
                    } else {
                        format!("{dir}/{inc}")
                    };
                    match rev_tree.resolve_with_links(&raw) {
                        Ok(Some(res)) => {
                            if seen.insert((res.logical.clone(), res.target.clone())) {
                                queue.push_back((res.logical, res.target));
                            }
                        }
                        Ok(None) => {}
                        Err(_) => has_unresolved = true,
                    }
                }
            }
            let (data_files, unresolved_build) = inline::scan_build_script_file(
                src,
                extra_data_include_names,
                extra_data_wrapper_names,
            );
            if unresolved_build {
                has_unresolved = true;
            }
            for bp in &base_paths {
                let dir = bp.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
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
        code_gen_dirs: all_code_gen_dirs,
        cargo_config_targets,
        cargo_manifest_targets,
        has_unresolved,
    }
}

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
