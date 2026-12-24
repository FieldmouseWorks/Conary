//! Exact git-tree materialization (`git ls-tree` + `git cat-file --batch`,
//! bypassing `.gitattributes` `export-ignore` and smudge filters) and the
//! `RUSTC_WORKSPACE_WRAPPER` helper that enables `--emit=mir` and/or logs exact
//! workspace `rustc` configuration signatures while preserving
//! `.cargo/config.toml` `rustflags`.
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::super::{Result, git};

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

/// Write a `RUSTC_WORKSPACE_WRAPPER` script that preserves `.cargo/config.toml`
/// `[build] rustflags`, `[target.*] rustflags`, and any caller wrapper,
/// optionally appends `--emit=mir`, and records every workspace crate's
/// compilation configuration (`crate|is_test|opt|target|sorted_cfgs`) into
/// `$CONARY_RUSTC_CONFIG_LOG` when set.
pub fn write_rustc_wrapper(dir: &Path, emit_mir: bool) -> Result<PathBuf> {
    let sh = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("sh"))
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("/bin/sh"));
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
         opt=\"\"\n\
         target=\"\"\n\
         cfgs=\"\"\n\
         nl='\n'\n\
         expect=\"\"\n\
         for arg in \"$@\"; do\n\
           if [ -n \"$expect\" ]; then\n\
             case \"$expect\" in\n\
               crate) crate=\"$arg\" ;;\n\
               cfg) cfgs=\"${{cfgs}}${{arg}}${{nl}}\" ;;\n\
               target) target=\"$arg\" ;;\n\
               codegen)\n\
                 case \"$arg\" in\n\
                   opt-level=*) opt=\"${{arg#opt-level=}}\" ;;\n\
                 esac ;;\n\
             esac\n\
             expect=\"\"\n\
             continue\n\
           fi\n\
           case \"$arg\" in\n\
             --crate-name) is_crate=1; add_mir=\"$emit_mir\"; expect=crate ;;\n\
             --crate-name=*) is_crate=1; add_mir=\"$emit_mir\"; crate=\"${{arg#--crate-name=}}\" ;;\n\
             --print|--print=*|-vV|--version) is_crate=0; add_mir=0; break ;;\n\
             --test) is_test=1 ;;\n\
             --cfg) expect=cfg ;;\n\
             --cfg=*) cfgs=\"${{cfgs}}${{arg#--cfg=}}${{nl}}\" ;;\n\
             --target) expect=target ;;\n\
             --target=*) target=\"${{arg#--target=}}\" ;;\n\
             -C) expect=codegen ;;\n\
             -Copt-level=*) opt=\"${{arg#-Copt-level=}}\" ;;\n\
           esac\n\
         done\n\
         if [ \"$is_crate\" = 1 ] && [ -n \"$log\" ] && [ \"$crate\" != \"___\" ]; then\n\
           sorted_cfgs=\"$(printf '%s' \"$cfgs\" | LC_ALL=C sort -u | tr '\\n' ',')\"\n\
           printf '%s|%s|%s|%s|%s\\n' \"$crate\" \"$is_test\" \"$opt\" \"$target\" \"$sorted_cfgs\" >> \"$log\"\n\
         fi\n\
         if [ -n \"$prev\" ]; then\n\
           if [ \"$add_mir\" = 1 ]; then exec \"$prev\" \"$@\" --emit=mir; else exec \"$prev\" \"$@\"; fi\n\
         else\n\
           if [ \"$add_mir\" = 1 ]; then exec \"$@\" --emit=mir; else exec \"$@\"; fi\n\
         fi\n",
        sh.display()
    );
    let name = if emit_mir {
        "mir-wrap.sh"
    } else {
        "cfg-wrap.sh"
    };
    let tmp = dir.join(format!("{name}.tmp"));
    let final_path = dir.join(name);
    std::fs::write(&tmp, script)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&tmp, &final_path)?;
    Ok(final_path)
}

/// Temporary directory holding a `RUSTC_WORKSPACE_WRAPPER` script that records
/// workspace `rustc` configuration signatures without emitting MIR.
pub struct ConfigRecorder {
    dir: tempfile::TempDir,
    wrapper: PathBuf,
}

impl ConfigRecorder {
    pub fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let wrapper = write_rustc_wrapper(dir.path(), false)?;
        Ok(Self { dir, wrapper })
    }

    pub fn wrapper_path(&self) -> &Path {
        &self.wrapper
    }

    pub fn log_path(&self, tree: &str) -> PathBuf {
        self.dir.path().join(format!("cfg-{tree}.log"))
    }
}

/// Read the deduplicated set of compile-configuration signatures logged by
/// [`write_rustc_wrapper`].
pub fn read_config_log(path: &Path) -> BTreeSet<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeSet::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}
