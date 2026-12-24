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
            "clippy" | "rustfmt" | "rust_analyzer" | "diagnostic"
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
    for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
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
                for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    if let Some(v) = cfg_tbl.get(key) {
                        scan_dep_table(v);
                    }
                }
            }
        }
    }
    out
}

/// Inspect a `Cargo.toml` for `[lib] proc-macro = true` (or `proc_macro = true`)
/// and all local `path = "..."` dependencies so the planner can identify local
/// procedural-macro crates and their transitive local path dependencies.
pub(super) fn extract_cargo_proc_macro_info(src: &str) -> (bool, Vec<String>) {
    let Ok(root) = parse_toml(src) else {
        return (false, Vec::new());
    };
    let is_proc_macro = matches!(
        root.get("lib"),
        Some(TomlValue::Table(lib))
            if matches!(lib.get("proc-macro"), Some(TomlValue::Scalar(s)) if s == "true")
                || matches!(lib.get("proc_macro"), Some(TomlValue::Scalar(s)) if s == "true")
    );
    let mut path_deps = Vec::new();
    let mut scan_dep_table = |val: &TomlValue| {
        if let TomlValue::Table(deps) = val {
            for v in deps.values() {
                if let TomlValue::Table(dep_tbl) = v
                    && let Some(TomlValue::Str(p)) = dep_tbl.get("path")
                    && !p.is_empty()
                {
                    path_deps.push(p.clone());
                }
            }
        }
    };
    for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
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
                for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    if let Some(v) = cfg_tbl.get(key) {
                        scan_dep_table(v);
                    }
                }
            }
        }
    }
    (is_proc_macro, path_deps)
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
    all: &[removal::Change],
) -> Result<()> {
    let CargoEntrySources {
        build_script_sources,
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
    );
    if has_unresolved {
        return Err(
            "repository contains an unparseable Cargo manifest/config, unresolvable Cargo/config symlink, or a build script with unresolvable `include!(...)`/`#[path]`/macro/IO dependencies that can activate tests without negative verification".into(),
        );
    }
    let has_any_build_script = !build_script_sources.is_empty();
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

fn collect_cargo_entry_sources(
    repo: &Path,
    base: &str,
    head: &str,
    extra_include_names: &BTreeSet<String>,
    extra_include_wrappers: &BTreeSet<String>,
    extra_data_include_names: &BTreeSet<String>,
    extra_data_wrapper_names: &BTreeSet<String>,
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
        let mut queue: VecDeque<(String, String)> = VecDeque::new();
        let mut cfg_seen = BTreeSet::new();
        let mut cfg_queue: VecDeque<(String, String)> = VecDeque::new();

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
        TomlValue::Table(spec) => spec.keys().any(|k| {
            matches!(
                k.as_str(),
                "features" | "default-features" | "optional" | "path" | "workspace" | "package"
            )
        }),
        _ => true,
    });
}
