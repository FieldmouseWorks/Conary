//! Exact git-tree materialization (`git ls-tree` + `git cat-file --batch`,
//! bypassing `.gitattributes` `export-ignore` and smudge filters) and the
//! `RUSTC_WORKSPACE_WRAPPER` helper that enables `--emit=mir` while preserving
//! `.cargo/config.toml` `rustflags`.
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

/// Write a tiny `RUSTC_WORKSPACE_WRAPPER` script that appends `--emit=mir` to
/// workspace crate compilations while preserving `.cargo/config.toml`
/// `[build] rustflags`, `[target.*] rustflags`, and any caller wrapper.
pub(super) fn write_mir_wrapper(dir: &Path) -> Result<PathBuf> {
    let sh = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("sh"))
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("/bin/sh"));
    let script = format!(
        "#!{}\n\
         prev=\"${{CONARY_PREV_WORKSPACE_WRAPPER:-}}\"\n\
         add_mir=0\n\
         for arg in \"$@\"; do\n\
           case \"$arg\" in\n\
             --crate-name) add_mir=1 ;;\n\
             --print|--print=*|-vV|--version) add_mir=0; break ;;\n\
           esac\n\
         done\n\
         if [ -n \"$prev\" ]; then\n\
           if [ \"$add_mir\" = 1 ]; then exec \"$prev\" \"$@\" --emit=mir; else exec \"$prev\" \"$@\"; fi\n\
         else\n\
           if [ \"$add_mir\" = 1 ]; then exec \"$@\" --emit=mir; else exec \"$@\"; fi\n\
         fi\n",
        sh.display()
    );
    let tmp = dir.join("mir-wrap.sh.tmp");
    let final_path = dir.join("mir-wrap.sh");
    std::fs::write(&tmp, script)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&tmp, &final_path)?;
    Ok(final_path)
}
