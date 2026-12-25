//! Exact git-tree materialization (`git ls-tree` + `git cat-file --batch`,
//! bypassing `.gitattributes` `export-ignore` and smudge filters), shared
//! `rustc` invocation argument parsing, `cargo_inspect` `rustc`/`rustdoc`
//! wrappers, and `.cargo/config*` target runner extraction.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::super::{Result, git, oid, repo_root};

/// Parsed behavior-changing flags and target identity from one `rustc`
/// invocation (used by `cn`'s `__conary-wrap rustc` and matched byte-for-byte
/// by `write_rustc_wrapper`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RustcInvocation {
    pub is_crate: bool,
    pub is_query: bool,
    pub crate_name: String,
    pub is_test: bool,
    pub edition: String,
    pub target: String,
    pub extra_filename: String,
    pub out_dir: String,
    pub src_file: String,
    pub cfg_sig: String,
}

/// Compute the lowercase hex BLAKE3 digest of a file on disk, if readable.
pub fn hash_file_blake3(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(blake3::hash(&bytes).to_hex().to_string())
}

/// Parse `rustc` CLI arguments (starting AFTER the `rustc` binary path itself)
/// into a canonical compile-configuration signature that handles both `-C` and
/// `--codegen`, preserves exact codegen flag ordering (last-one-wins in rustc),
/// and captures `@argfile` response files.
pub fn parse_rustc_invocation(args: &[String]) -> RustcInvocation {
    let mut inv = RustcInvocation::default();
    let mut cfgs: BTreeSet<String> = BTreeSet::new();
    let mut cg: Vec<String> = Vec::new();
    let mut expect: Option<&str> = None;

    fn push_codegen(val: &str, extra_fn: &mut String, cg: &mut Vec<String>) {
        if let Some(ef) = val.strip_prefix("extra-filename=") {
            *extra_fn = ef.to_owned();
            return;
        }
        if val.starts_with("metadata=")
            || val.starts_with("incremental=")
            || val.starts_with("linker=")
            || val.starts_with("link-arg=")
            || val.starts_with("link-args=")
        {
            return;
        }
        cg.push(format!("C:{val}"));
    }

    for arg in args {
        if let Some(kind) = expect.take() {
            match kind {
                "crate" => inv.crate_name = arg.clone(),
                "edition" => inv.edition = arg.clone(),
                "cfg" => {
                    cfgs.insert(arg.clone());
                }
                "target" => inv.target = arg.clone(),
                "out-dir" => inv.out_dir = arg.clone(),
                "unstable" => cg.push(format!("Z:{arg}")),
                "codegen" => push_codegen(arg, &mut inv.extra_filename, &mut cg),
                "skip" => {}
                _ => {}
            }
            continue;
        }
        if arg == "--crate-name" {
            inv.is_crate = true;
            expect = Some("crate");
        } else if let Some(v) = arg.strip_prefix("--crate-name=") {
            inv.is_crate = true;
            inv.crate_name = v.to_owned();
        } else if arg == "--print"
            || arg.starts_with("--print=")
            || arg == "-vV"
            || arg == "--version"
        {
            inv.is_crate = false;
            inv.is_query = true;
            break;
        } else if arg == "--test" {
            inv.is_test = true;
        } else if arg == "--edition" {
            expect = Some("edition");
        } else if let Some(v) = arg.strip_prefix("--edition=") {
            inv.edition = v.to_owned();
        } else if arg == "--cfg" {
            expect = Some("cfg");
        } else if let Some(v) = arg.strip_prefix("--cfg=") {
            cfgs.insert(v.to_owned());
        } else if arg == "--target" {
            expect = Some("target");
        } else if let Some(v) = arg.strip_prefix("--target=") {
            inv.target = v.to_owned();
        } else if arg == "--out-dir" {
            expect = Some("out-dir");
        } else if let Some(v) = arg.strip_prefix("--out-dir=") {
            inv.out_dir = v.to_owned();
        } else if arg == "-C" || arg == "--codegen" {
            expect = Some("codegen");
        } else if let Some(v) = arg.strip_prefix("-C") {
            push_codegen(v, &mut inv.extra_filename, &mut cg);
        } else if let Some(v) = arg.strip_prefix("--codegen=") {
            push_codegen(v, &mut inv.extra_filename, &mut cg);
        } else if arg == "-Z" {
            expect = Some("unstable");
        } else if let Some(v) = arg.strip_prefix("-Z") {
            cg.push(format!("Z:{v}"));
        } else if arg == "-O" {
            cg.push("C:opt-level=2".to_owned());
        } else if arg == "-g" {
            cg.push("C:debuginfo=2".to_owned());
        } else if let Some(resp) = arg.strip_prefix('@') {
            let digest = hash_file_blake3(Path::new(resp)).unwrap_or_else(|| "missing".to_owned());
            cg.push(format!("ARGFILE:{digest}"));
        } else if matches!(
            arg.as_str(),
            "--crate-type"
                | "--emit"
                | "--extern"
                | "--error-format"
                | "--json"
                | "--check-cfg"
                | "--remap-path-prefix"
                | "--cap-lints"
                | "--color"
                | "--diagnostic-width"
                | "-L"
                | "-l"
                | "-o"
                | "-A"
                | "-W"
                | "-D"
                | "-F"
                | "--allow"
                | "--warn"
                | "--deny"
                | "--forbid"
                | "--force-warn"
                | "--sysroot"
        ) {
            expect = Some("skip");
        } else if !arg.starts_with('-') && arg.ends_with(".rs") && inv.src_file.is_empty() {
            inv.src_file = arg.clone();
        }
    }

    if inv.is_crate && !inv.is_query && inv.crate_name != "___" {
        let sorted_cfgs = if cfgs.is_empty() {
            String::new()
        } else {
            let mut s = cfgs.into_iter().collect::<Vec<_>>().join(",");
            s.push(',');
            s
        };
        let ordered_cg = if cg.is_empty() {
            String::new()
        } else {
            let mut s = cg.join(",");
            s.push(',');
            s
        };
        inv.cfg_sig = format!(
            "{}|{}|{}|{}|{}|{}",
            inv.crate_name,
            if inv.is_test { "1" } else { "0" },
            inv.edition,
            inv.target,
            sorted_cfgs,
            ordered_cg
        );
    }

    inv
}

/// Materialize every tracked blob and symlink in `tree` verbatim into `dest`
/// using `git ls-tree` + `git cat-file --batch`, never running `git archive`,
/// `.gitattributes` `export-ignore`, `export-subst`, or smudge filters.
pub(super) fn materialize_tree(repo: &Path, tree: &str, dest: &Path) -> Result<()> {
    let ls = git(repo, &["ls-tree", "-r", "-z", "--full-tree", tree])?;
    let mut entries: Vec<(String, String, String)> = Vec::new();
    for raw in ls.split('\0') {
        if raw.is_empty() {
            continue;
        }
        let Some((meta, path)) = raw.split_once('\t') else {
            return Err("malformed git ls-tree entry".into());
        };
        let mut parts = meta.split_whitespace();
        let mode = parts.next().ok_or("missing git mode")?;
        let kind = parts.next().ok_or("missing git object kind")?;
        let obj_id = parts.next().ok_or("missing git object id")?;
        if kind != "blob" {
            return Err(format!(
                "unsupported git tree entry `{path}` ({mode} {kind}); cannot materialize"
            )
            .into());
        }
        if !matches!(mode, "100644" | "100755" | "120000") {
            return Err(format!("unsupported git file mode `{mode}` for `{path}`").into());
        }
        if path.is_empty()
            || path.starts_with('/')
            || path.split('/').any(|seg| seg.is_empty() || seg == "..")
        {
            return Err(format!("unsafe path `{path}` in git tree {tree}").into());
        }
        entries.push((mode.to_owned(), obj_id.to_owned(), path.to_owned()));
    }
    if entries.is_empty() {
        return Ok(());
    }

    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("missing git cat-file stdin")?;
    let stdout = child.stdout.take().ok_or("missing git cat-file stdout")?;
    let oids: Vec<String> = entries.iter().map(|(_, id, _)| id.clone()).collect();

    let read_result: Result<()> = std::thread::scope(|s| {
        let writer = s.spawn(move || -> std::io::Result<()> {
            for id in &oids {
                writeln!(stdin, "{id}")?;
            }
            drop(stdin);
            Ok(())
        });

        let mut reader = BufReader::new(stdout);
        let mut header = String::new();
        for (mode, expected_id, rel_path) in &entries {
            header.clear();
            let n = reader.read_line(&mut header)?;
            if n == 0 {
                return Err(format!("unexpected EOF reading git blob {expected_id}").into());
            }
            let parts: Vec<&str> = header.trim_end_matches('\n').split(' ').collect();
            if parts.len() != 3 || parts[1] != "blob" {
                return Err(format!(
                    "unexpected git cat-file header for `{rel_path}`: {}",
                    header.trim()
                )
                .into());
            }
            let size: usize = parts[2].parse()?;
            let mut buf = vec![0u8; size];
            reader.read_exact(&mut buf)?;
            let mut nl = [0u8; 1];
            reader.read_exact(&mut nl)?;

            let target = dest.join(rel_path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if mode == "120000" {
                std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(&buf), &target)?;
            } else {
                std::fs::write(&target, &buf)?;
                if mode == "100755" {
                    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
                }
            }
        }

        writer
            .join()
            .map_err(|_| "git cat-file writer thread panicked")??;
        Ok(())
    });

    let status = child.wait()?;
    read_result?;
    if !status.success() {
        return Err(format!("git cat-file --batch failed on tree {tree}: {status}").into());
    }
    Ok(())
}

fn find_sh() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("sh"))
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("/bin/sh"))
}

fn write_executable_script(dir: &Path, name: &str, content: &str) -> Result<PathBuf> {
    let tmp = dir.join(format!("{name}.tmp"));
    let final_path = dir.join(name);
    std::fs::write(&tmp, content)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&tmp, &final_path)?;
    Ok(final_path)
}

/// Write a `RUSTC_WORKSPACE_WRAPPER` script used during `cargo_inspect` that
/// preserves `.cargo/config.toml` `rustflags`, appends `--emit=mir`, and logs
/// exact order-preserving compile-configuration signatures matching
/// [`parse_rustc_invocation`].
pub(super) fn write_rustc_wrapper(dir: &Path, emit_mir: bool) -> Result<PathBuf> {
    let sh = find_sh();
    let mir_flag = if emit_mir { "1" } else { "0" };
    let script = format!(
        "#!{}\n\
         prev=\"${{CONARY_PREV_WORKSPACE_WRAPPER:-}}\"\n\
         log=\"${{CONARY_RUSTC_CONFIG_LOG:-}}\"\n\
         emit_mir={mir_flag}\n\
         add_mir=0\n\
         is_crate=0\n\
         crate=\"\"\n\
         is_test=0\n\
         edition=\"\"\n\
         target=\"\"\n\
         out_dir=\"\"\n\
         extra_fn=\"\"\n\
         src_file=\"\"\n\
         cfgs=\"\"\n\
         cg=\"\"\n\
         nl='\n'\n\
         expect=\"\"\n\
         idx=0\n\
         for arg in \"$@\"; do\n\
           idx=$((idx + 1))\n\
           if [ \"$idx\" = 1 ]; then continue; fi\n\
           if [ -n \"$expect\" ]; then\n\
             case \"$expect\" in\n\
               crate) crate=\"$arg\" ;;\n\
               edition) edition=\"$arg\" ;;\n\
               cfg) cfgs=\"${{cfgs}}${{arg}}${{nl}}\" ;;\n\
               target) target=\"$arg\" ;;\n\
               out_dir) out_dir=\"$arg\" ;;\n\
               unstable) cg=\"${{cg}}Z:${{arg}},\" ;;\n\
               codegen)\n\
                 case \"$arg\" in\n\
                   extra-filename=*) extra_fn=\"${{arg#extra-filename=}}\" ;;\n\
                   metadata=*|incremental=*|linker=*|link-arg=*|link-args=*) ;;\n\
                   *) cg=\"${{cg}}C:${{arg}},\" ;;\n\
                 esac ;;\n\
               skip) ;;\n\
             esac\n\
             expect=\"\"\n\
             continue\n\
           fi\n\
           case \"$arg\" in\n\
             --crate-name) is_crate=1; add_mir=\"$emit_mir\"; expect=crate ;;\n\
             --crate-name=*) is_crate=1; add_mir=\"$emit_mir\"; crate=\"${{arg#--crate-name=}}\" ;;\n\
             --print|--print=*|-vV|--version) is_crate=0; add_mir=0; break ;;\n\
             --test) is_test=1 ;;\n\
             --edition) expect=edition ;;\n\
             --edition=*) edition=\"${{arg#--edition=}}\" ;;\n\
             --cfg) expect=cfg ;;\n\
             --cfg=*) cfgs=\"${{cfgs}}${{arg#--cfg=}}${{nl}}\" ;;\n\
             --target) expect=target ;;\n\
             --target=*) target=\"${{arg#--target=}}\" ;;\n\
             --out-dir) expect=out_dir ;;\n\
             --out-dir=*) out_dir=\"${{arg#--out-dir=}}\" ;;\n\
             -C|--codegen) expect=codegen ;;\n\
             -Cextra-filename=*) extra_fn=\"${{arg#-Cextra-filename=}}\" ;;\n\
             --codegen=extra-filename=*) extra_fn=\"${{arg#--codegen=extra-filename=}}\" ;;\n\
             -Cmetadata=*|-Cincremental=*|-Clinker=*|-Clink-arg=*|-Clink-args=*) ;;\n\
             --codegen=metadata=*|--codegen=incremental=*|--codegen=linker=*|--codegen=link-arg=*|--codegen=link-args=*) ;;\n\
             -C*) cg=\"${{cg}}C:${{arg#-C}},\" ;;\n\
             --codegen=*) cg=\"${{cg}}C:${{arg#--codegen=}},\" ;;\n\
             -Z) expect=unstable ;;\n\
             -Z*) cg=\"${{cg}}Z:${{arg#-Z}},\" ;;\n\
             -O) cg=\"${{cg}}C:opt-level=2,\" ;;\n\
             -g) cg=\"${{cg}}C:debuginfo=2,\" ;;\n\
             @*) cg=\"${{cg}}ARGFILE:${{arg#@}},\" ;;\n\
             --crate-type|--emit|--extern|--error-format|--json|--check-cfg|--remap-path-prefix|--cap-lints|--color|--diagnostic-width|-L|-l|-o|-A|-W|-D|-F|--allow|--warn|--deny|--forbid|--force-warn|--sysroot) expect=skip ;;\n\
             -*) ;;\n\
             *.rs) if [ -z \"$src_file\" ]; then src_file=\"$arg\"; fi ;;\n\
           esac\n\
         done\n\
         if [ \"$is_crate\" = 1 ] && [ -n \"$log\" ] && [ \"$crate\" != \"___\" ]; then\n\
           sorted_cfgs=\"$(printf '%s' \"$cfgs\" | LC_ALL=C sort -u | tr '\\n' ',')\"\n\
           printf 'CFG|%s|%s|%s|%s|%s|%s\\n' \"$crate\" \"$is_test\" \"$edition\" \"$target\" \"$sorted_cfgs\" \"$cg\" >> \"$log\"\n\
           if [ \"$add_mir\" = 1 ] && [ -n \"$out_dir\" ]; then\n\
             printf 'MIR|%s|%s|%s|%s/%s%s.mir\\n' \"$crate\" \"$is_test\" \"$src_file\" \"$out_dir\" \"$crate\" \"$extra_fn\" >> \"$log\"\n\
           fi\n\
         fi\n\
         if [ -n \"$prev\" ]; then\n\
           if [ \"$add_mir\" = 1 ]; then exec \"$prev\" \"$@\" --emit=mir; else exec \"$prev\" \"$@\"; fi\n\
         else\n\
           if [ \"$add_mir\" = 1 ]; then exec \"$@\" --emit=mir; else exec \"$@\"; fi\n\
         fi\n",
        sh.display()
    );
    write_executable_script(dir, "mir-wrap.sh", &script)
}

/// Write a `RUSTDOC` wrapper used during `cargo_inspect`'s unified
/// `cargo test --workspace --doc -- --list` so every `rustdoc` invocation's
/// `CARGO_MANIFEST_DIR`, `--crate-name`, `src_file`, and `stdout` are captured
/// per package without losing workspace feature unification.
pub(super) fn write_rustdoc_list_wrapper(dir: &Path) -> Result<PathBuf> {
    let sh = find_sh();
    let script = format!(
        "#!{}\n\
         log=\"${{CONARY_DOC_LIST_LOG:-}}\"\n\
         prev=\"${{CONARY_PREV_RUSTDOC:-rustdoc}}\"\n\
         is_test=0\n\
         crate=\"\"\n\
         src_file=\"\"\n\
         expect=\"\"\n\
         for arg in \"$@\"; do\n\
           if [ -n \"$expect\" ]; then\n\
             case \"$expect\" in\n\
               crate) crate=\"$arg\" ;;\n\
               skip) ;;\n\
             esac\n\
             expect=\"\"\n\
             continue\n\
           fi\n\
           case \"$arg\" in\n\
             --test) is_test=1 ;;\n\
             --crate-name) expect=crate ;;\n\
             --crate-name=*) crate=\"${{arg#--crate-name=}}\" ;;\n\
             --edition|--crate-type|--color|--test-run-directory|--test-runtool|--test-runtool-arg|--test-args|--extern|--error-format|--json|--check-cfg|--cfg|-L|-C|--codegen|-Z|-A|-W|-D|-F|--target|--out-dir|--sysroot) expect=skip ;;\n\
             -*) ;;\n\
             *.rs) if [ -z \"$src_file\" ]; then src_file=\"$arg\"; fi ;;\n\
           esac\n\
         done\n\
         if [ -z \"$log\" ] || [ \"$is_test\" != 1 ]; then\n\
           exec \"$prev\" \"$@\"\n\
         fi\n\
         tmp=\"$(mktemp)\"\n\
         \"$prev\" \"$@\" >\"$tmp\"\n\
         rc=$?\n\
         cat \"$tmp\"\n\
         {{\n\
           printf '===CONARY_DOC_BEGIN===|%s|%s|%s\\n' \"$crate\" \"${{CARGO_MANIFEST_DIR:-}}\" \"$src_file\"\n\
           cat \"$tmp\"\n\
           printf '\\n===CONARY_DOC_END===\\n'\n\
         }} >> \"$log\"\n\
         rm -f \"$tmp\"\n\
         exit \"$rc\"\n",
        sh.display()
    );
    write_executable_script(dir, "rustdoc-list-wrap.sh", &script)
}

/// Read the deduplicated set of compile-configuration signatures logged by
/// [`write_rustc_wrapper`].
pub fn read_config_log(path: &Path) -> BTreeSet<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeSet::new();
    };
    text.lines()
        .map(str::trim)
        .filter_map(|l| l.strip_prefix("CFG|").map(str::to_owned))
        .collect()
}

/// Read `MIR|<crate>|<is_test>|<src_file>|<mir_path>` entries recorded by
/// `mir-wrap.sh` so binary/example `.mir` files emitted under `deps/` or
/// `build/<pkg>/<hash>/out/` are resolved reliably even when Cargo's artifact
/// `filenames` only list the copied final executable.
pub(super) fn read_mir_log(
    path: &Path,
    ws_root: &Path,
    canonical_root: &Path,
) -> std::collections::BTreeMap<(String, bool, String), PathBuf> {
    let mut out = std::collections::BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return out;
    };
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("MIR|") else {
            continue;
        };
        let parts: Vec<&str> = rest.splitn(4, '|').collect();
        if parts.len() != 4 {
            continue;
        }
        let crate_name = parts[0].to_owned();
        let is_test = parts[1] == "1";
        let raw_src = parts[2];
        let mir_path = PathBuf::from(parts[3]);
        if !mir_path.is_file() {
            continue;
        }
        let src_full = if Path::new(raw_src).is_absolute() {
            PathBuf::from(raw_src)
        } else {
            ws_root.join(raw_src)
        };
        let src_rel = super::parse::lexical_to_rel(&src_full, canonical_root)
            .or_else(|| super::parse::canonicalize_to_rel(raw_src, ws_root, canonical_root))
            .unwrap_or_else(|| raw_src.to_owned());
        out.insert((crate_name, is_test, src_rel), mir_path);
    }
    out
}

/// Detect the active `rustc` host target triple (e.g. `x86_64-unknown-linux-gnu`).
pub fn host_target_triple() -> Option<String> {
    let out = Command::new("rustc").arg("-vV").output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("host:").map(|v| v.trim().to_owned()))
}

/// Format a target triple into Cargo's `CARGO_TARGET_<TRIPLE>_RUNNER` env var.
pub fn target_runner_env_var(triple: &str) -> String {
    let normalized: String = triple
        .chars()
        .map(|c| match c {
            '-' | '.' => '_',
            other => other.to_ascii_uppercase(),
        })
        .collect();
    format!("CARGO_TARGET_{normalized}_RUNNER")
}

/// Return all active target triples (the host triple plus any `--target` flag
/// supplied in `cargo_args`).
pub fn extract_target_triples(cargo_args: &[String]) -> Vec<String> {
    let mut triples = BTreeSet::new();
    if let Some(host) = host_target_triple() {
        triples.insert(host);
    }
    let mut iter = cargo_args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--target" {
            if let Some(t) = iter.next() {
                triples.insert(t.clone());
            }
        } else if let Some(t) = arg.strip_prefix("--target=") {
            triples.insert(t.to_owned());
        }
    }
    triples.into_iter().collect()
}

/// Resolve any Cargo `[target.<triple>] runner = ...` configured in
/// `.cargo/config.toml` or `.cargo/config` inside git `tree` (or
/// `$CARGO_HOME/config*`) so instrumenting `CARGO_TARGET_<TRIPLE>_RUNNER`
/// chains the effective Cargo runner instead of silently replacing it.
///
/// Fails closed if `[target.'cfg(...)']` configures a `runner` (whose cfg
/// predicate cannot be silently ignored) or if a `runner` value cannot be
/// parsed cleanly.
pub fn resolve_configured_runners(
    repo: &Path,
    tree: &str,
    triples: &[String],
) -> Result<BTreeMap<String, Vec<String>>> {
    let root = repo_root(repo)?;
    oid(tree)?;
    let mut runners: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let triple_set: BTreeSet<&str> = triples.iter().map(String::as_str).collect();

    // Lowest precedence: $CARGO_HOME/config or $CARGO_HOME/config.toml.
    if let Ok(home) = std::env::var("CARGO_HOME")
        && !home.is_empty()
    {
        for fname in ["config", "config.toml"] {
            let p = Path::new(&home).join(fname);
            if let Ok(text) = std::fs::read_to_string(&p) {
                parse_cargo_config_runners(
                    &text,
                    &p.display().to_string(),
                    &triple_set,
                    &mut runners,
                )?;
            }
        }
    }

    // Repo configs in git `tree`, ordered shallowest-to-deepest (and `config`
    // before `config.toml` at the same depth so `config.toml` wins).
    let ls = git(&root, &["ls-tree", "-r", "-z", "--name-only", tree])?;
    let mut config_paths: Vec<&str> = ls
        .split('\0')
        .filter(|p| {
            *p == ".cargo/config"
                || *p == ".cargo/config.toml"
                || p.ends_with("/.cargo/config")
                || p.ends_with("/.cargo/config.toml")
        })
        .collect();
    config_paths.sort_by_key(|p| {
        (
            p.matches('/').count(),
            if p.ends_with(".toml") { 1u8 } else { 0u8 },
            *p,
        )
    });

    for rel in config_paths {
        let text = git(&root, &["cat-file", "-p", &format!("{tree}:{rel}")])?;
        parse_cargo_config_runners(&text, rel, &triple_set, &mut runners)?;
    }

    Ok(runners)
}

fn parse_cargo_config_runners(
    text: &str,
    source: &str,
    triples: &BTreeSet<&str>,
    out: &mut BTreeMap<String, Vec<String>>,
) -> Result<()> {
    let logical_lines = join_multiline_toml_values(text);
    let mut current_target: Option<String> = None;

    for raw in logical_lines {
        let line = strip_toml_comment(&raw).trim().to_owned();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let header = line.trim_matches(|c| c == '[' || c == ']').trim();
            current_target = parse_target_header(header);
            continue;
        }
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        let key = lhs.trim();
        let val = rhs.trim();

        let matched_target = if key == "runner" {
            current_target.clone()
        } else if let Some(rest) = key.strip_prefix("target.") {
            if let Some(t) = rest.strip_suffix(".runner") {
                Some(unquote_toml_key(t.trim()))
            } else if val.starts_with('{') && val.contains("runner") {
                let target_name = unquote_toml_key(rest.trim());
                if let Some(inner_val) = extract_inline_table_runner(val) {
                    apply_target_runner(&target_name, &inner_val, source, triples, out)?;
                }
                continue;
            } else {
                None
            }
        } else {
            None
        };

        if let Some(target_name) = matched_target {
            apply_target_runner(&target_name, val, source, triples, out)?;
        }
    }
    Ok(())
}

fn apply_target_runner(
    target_name: &str,
    val: &str,
    source: &str,
    triples: &BTreeSet<&str>,
    out: &mut BTreeMap<String, Vec<String>>,
) -> Result<()> {
    if target_name.starts_with("cfg(") {
        return Err(format!(
            "unsupported `[target.'{target_name}'] runner` in `{source}`; set a triple-specific target runner or `CARGO_TARGET_<TRIPLE>_RUNNER`"
        )
        .into());
    }
    if !triples.contains(target_name) {
        return Ok(());
    }
    let argv = parse_toml_runner_value(val).ok_or_else(|| {
        format!("cannot parse `runner = {val}` for target `{target_name}` in `{source}`")
    })?;
    if argv.is_empty() {
        return Err(format!("empty `runner` configured for `{target_name}` in `{source}`").into());
    }
    out.insert(target_name.to_owned(), argv);
    Ok(())
}

fn join_multiline_toml_values(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    for raw_line in text.lines() {
        let stripped = strip_toml_comment(raw_line);
        if bracket_depth == 0 && brace_depth == 0 {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            cur.push_str(stripped.trim());
        } else {
            cur.push(' ');
            cur.push_str(stripped.trim());
        }
        let (bd, cd) = count_unquoted_delims(stripped);
        bracket_depth = (bracket_depth as isize + bd).max(0) as usize;
        brace_depth = (brace_depth as isize + cd).max(0) as usize;
        if bracket_depth == 0 && brace_depth == 0 && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_dq => {
                i += 2;
                continue;
            }
            b'"' if !in_sq => in_dq = !in_dq,
            b'\'' if !in_dq => in_sq = !in_sq,
            b'#' if !in_dq && !in_sq => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn count_unquoted_delims(line: &str) -> (isize, isize) {
    let bytes = line.as_bytes();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut brackets = 0isize;
    let mut braces = 0isize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_dq => {
                i += 2;
                continue;
            }
            b'"' if !in_sq => in_dq = !in_dq,
            b'\'' if !in_dq => in_sq = !in_sq,
            b'[' if !in_dq && !in_sq => brackets += 1,
            b']' if !in_dq && !in_sq => brackets -= 1,
            b'{' if !in_dq && !in_sq => braces += 1,
            b'}' if !in_dq && !in_sq => braces -= 1,
            _ => {}
        }
        i += 1;
    }
    (brackets, braces)
}

fn parse_target_header(header: &str) -> Option<String> {
    let rest = header.strip_prefix("target.")?;
    Some(unquote_toml_key(rest.trim()))
}

fn unquote_toml_key(raw: &str) -> String {
    if (raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2)
        || (raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2)
    {
        raw[1..raw.len() - 1].to_owned()
    } else {
        raw.to_owned()
    }
}

fn extract_inline_table_runner(val: &str) -> Option<String> {
    let inner = val.strip_prefix('{')?.strip_suffix('}')?.trim();
    let idx = inner.find("runner")?;
    let after = inner[idx + "runner".len()..].trim_start();
    let after_eq = after.strip_prefix('=')?.trim_start();
    if after_eq.starts_with('[') {
        let end = after_eq.find(']')?;
        Some(after_eq[..=end].to_owned())
    } else if let Some(q) = after_eq.chars().next().filter(|c| *c == '"' || *c == '\'') {
        let mut i = 1;
        let bytes = after_eq.as_bytes();
        while i < bytes.len() {
            if q == '"' && bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == q as u8 {
                return Some(after_eq[..=i].to_owned());
            }
            i += 1;
        }
        None
    } else {
        None
    }
}

fn parse_toml_runner_value(val: &str) -> Option<Vec<String>> {
    let trimmed = val.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let inner = trimmed[1..trimmed.len() - 1].trim();
        let mut items = Vec::new();
        let bytes = inner.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let (s, next) = parse_toml_string(inner, i)?;
            items.push(s);
            i = next;
        }
        Some(items)
    } else {
        let (s, next) = parse_toml_string(trimmed, 0)?;
        if !trimmed[next..].trim().is_empty() {
            return None;
        }
        Some(s.split_whitespace().map(str::to_owned).collect())
    }
}

fn parse_toml_string(src: &str, start: usize) -> Option<(String, usize)> {
    let bytes = src.as_bytes();
    if start >= bytes.len() {
        return None;
    }
    match bytes[start] {
        b'\'' => {
            let mut i = start + 1;
            while i < bytes.len() && bytes[i] != b'\'' {
                i += 1;
            }
            if i >= bytes.len() {
                return None;
            }
            Some((src[start + 1..i].to_owned(), i + 1))
        }
        b'"' => {
            let mut out = String::new();
            let mut i = start + 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    let esc = match bytes[i + 1] {
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'\\' => '\\',
                        b'"' => '"',
                        other => other as char,
                    };
                    out.push(esc);
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    return Some((out, i + 1));
                }
                let ch = src[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
            None
        }
        _ => None,
    }
}
