//! Exact git-tree materialization (`git ls-tree` + `git cat-file --batch`,
//! bypassing `.gitattributes` `export-ignore` and smudge filters) and the
//! `RUSTC_WORKSPACE_WRAPPER`, `CARGO_TARGET_<TRIPLE>_RUNNER`, and `RUSTDOC`
//! instrumentation wrappers used to verify compile configuration and exact
//! per-target test execution without allowing test stdout to forge coverage.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::super::{Result, git};

/// Workspace binary compiled during `--build`/`--run`, recorded by
/// `RUSTC_WORKSPACE_WRAPPER` so executed test binaries map back to exact
/// `TargetKey`s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedBinary {
    pub crate_name: String,
    pub is_test: bool,
    pub src_file: String,
    pub manifest_dir: String,
    pub cwd: String,
}

/// One isolated process execution recorded by `CARGO_TARGET_<TRIPLE>_RUNNER`
/// or `RUSTDOC` during `--run`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordedRun {
    Test {
        exe: String,
        exit_code: i32,
        args: Vec<String>,
        stdout: String,
        stderr: String,
    },
    Doc {
        crate_name: String,
        src: String,
        exit_code: i32,
        stdout: String,
        stderr: String,
    },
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

/// Write a `RUSTC_WORKSPACE_WRAPPER` script that preserves `.cargo/config.toml`
/// `[build] rustflags`, `[target.*] rustflags`, and any caller wrapper,
/// optionally appends `--emit=mir`, and records every workspace crate's full
/// behavior-changing compilation configuration (`CFG|...`) and test-binary
/// identity (`BIN|...`) into `$CONARY_RUSTC_CONFIG_LOG` when set.
pub fn write_rustc_wrapper(dir: &Path, emit_mir: bool) -> Result<PathBuf> {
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
         extra_fn=\"\"\n\
         src_file=\"\"\n\
         cfgs=\"\"\n\
         cg=\"\"\n\
         nl='\n'\n\
         expect=\"\"\n\
         idx=0\n\
         for arg in \"$@\"; do\n\
           idx=$((idx + 1))\n\
           if [ \"$idx\" = 1 ]; then\n\
             continue\n\
           fi\n\
           if [ -n \"$expect\" ]; then\n\
             case \"$expect\" in\n\
               crate) crate=\"$arg\" ;;\n\
               edition) edition=\"$arg\" ;;\n\
               cfg) cfgs=\"${{cfgs}}${{arg}}${{nl}}\" ;;\n\
               target) target=\"$arg\" ;;\n\
               unstable) cg=\"${{cg}}Z:${{arg}}${{nl}}\" ;;\n\
               codegen)\n\
                 case \"$arg\" in\n\
                   extra-filename=*) extra_fn=\"${{arg#extra-filename=}}\" ;;\n\
                   metadata=*|incremental=*|linker=*|link-arg=*|link-args=*) ;;\n\
                   *) cg=\"${{cg}}C:${{arg}}${{nl}}\" ;;\n\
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
             -C) expect=codegen ;;\n\
             -Cextra-filename=*) extra_fn=\"${{arg#-Cextra-filename=}}\" ;;\n\
             -Cmetadata=*|-Cincremental=*|-Clinker=*|-Clink-arg=*|-Clink-args=*) ;;\n\
             -C*) cg=\"${{cg}}C:${{arg#-C}}${{nl}}\" ;;\n\
             -Z) expect=unstable ;;\n\
             -Z*) cg=\"${{cg}}Z:${{arg#-Z}}${{nl}}\" ;;\n\
             -O) cg=\"${{cg}}C:opt-level=2${{nl}}\" ;;\n\
             --crate-type|--emit|--out-dir|--extern|--error-format|--json|--check-cfg|--remap-path-prefix|--cap-lints|--color|--diagnostic-width|-L|-l|-o|-A|-W|-D|-F|--allow|--warn|--deny|--forbid|--force-warn|--sysroot) expect=skip ;;\n\
             -*) ;;\n\
             *.rs) if [ -z \"$src_file\" ]; then src_file=\"$arg\"; fi ;;\n\
           esac\n\
         done\n\
         if [ \"$is_crate\" = 1 ] && [ -n \"$log\" ] && [ \"$crate\" != \"___\" ]; then\n\
           sorted_cfgs=\"$(printf '%s' \"$cfgs\" | LC_ALL=C sort -u | tr '\\n' ',')\"\n\
           sorted_cg=\"$(printf '%s' \"$cg\" | LC_ALL=C sort -u | tr '\\n' ',')\"\n\
           printf 'CFG|%s|%s|%s|%s|%s|%s\\n' \"$crate\" \"$is_test\" \"$edition\" \"$target\" \"$sorted_cfgs\" \"$sorted_cg\" >> \"$log\"\n\
           if [ -n \"$extra_fn\" ]; then\n\
             printf 'BIN|%s%s|%s|%s|%s|%s|%s\\n' \"$crate\" \"$extra_fn\" \"$is_test\" \"$crate\" \"$src_file\" \"${{CARGO_MANIFEST_DIR:-}}\" \"$(pwd)\" >> \"$log\"\n\
           fi\n\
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
    write_executable_script(dir, name, &script)
}

/// Write a `CARGO_TARGET_<TRIPLE>_RUNNER` wrapper that isolates every executed
/// test binary's stdout, stderr, exit code, and executable path into a private
/// recording directory while unsetting all `CONARY_*` env vars before executing
/// test code so tests cannot locate or forge records.
fn write_test_runner_wrapper(dir: &Path) -> Result<PathBuf> {
    let sh = find_sh();
    let script = format!(
        "#!{}\n\
         rec_dir=\"${{CONARY_TEST_RUN_DIR:-}}\"\n\
         prev=\"${{CONARY_PREV_TEST_RUNNER:-}}\"\n\
         unset CONARY_TEST_RUN_DIR CONARY_PREV_TEST_RUNNER CONARY_RUSTC_CONFIG_LOG CONARY_PREV_WORKSPACE_WRAPPER CONARY_PREV_RUSTDOC\n\
         if [ -z \"$rec_dir\" ]; then\n\
           if [ -n \"$prev\" ]; then exec $prev \"$@\"; else exec \"$@\"; fi\n\
         fi\n\
         exe=\"$1\"\n\
         rec=\"$(mktemp \"$rec_dir/rec.XXXXXX\")\"\n\
         if [ -n \"$prev\" ]; then\n\
           $prev \"$@\" >\"$rec.stdout\" 2>\"$rec.stderr\"\n\
           rc=$?\n\
         else\n\
           \"$@\" >\"$rec.stdout\" 2>\"$rec.stderr\"\n\
           rc=$?\n\
         fi\n\
         cat \"$rec.stdout\"\n\
         cat \"$rec.stderr\" >&2\n\
         {{\n\
           printf 'KIND=TEST\\n'\n\
           printf 'EXE=%s\\n' \"$exe\"\n\
           printf 'RC=%s\\n' \"$rc\"\n\
           shift\n\
           for a in \"$@\"; do\n\
             printf 'ARG=%s\\n' \"$a\"\n\
           done\n\
         }} >\"$rec.meta.tmp\"\n\
         mv \"$rec.meta.tmp\" \"$rec.meta\"\n\
         exit \"$rc\"\n",
        sh.display()
    );
    write_executable_script(dir, "runner-wrap.sh", &script)
}

/// Write a `RUSTDOC` wrapper that records every `rustdoc --test` invocation's
/// crate name, source file, exit code, stdout, and stderr into the private
/// recording directory while unsetting `CONARY_*` before running `rustdoc`.
fn write_rustdoc_wrapper(dir: &Path) -> Result<PathBuf> {
    let sh = find_sh();
    let script = format!(
        "#!{}\n\
         rec_dir=\"${{CONARY_TEST_RUN_DIR:-}}\"\n\
         prev=\"${{CONARY_PREV_RUSTDOC:-rustdoc}}\"\n\
         unset CONARY_TEST_RUN_DIR CONARY_PREV_TEST_RUNNER CONARY_RUSTC_CONFIG_LOG CONARY_PREV_WORKSPACE_WRAPPER CONARY_PREV_RUSTDOC\n\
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
             --edition|--crate-type|--color|--test-run-directory|--test-runtool|--test-runtool-arg|--test-args|--extern|--error-format|--json|--check-cfg|--cfg|-L|-C|-Z|-A|-W|-D|-F|--target|--out-dir|--sysroot) expect=skip ;;\n\
             -*) ;;\n\
             *.rs) if [ -z \"$src_file\" ]; then src_file=\"$arg\"; fi ;;\n\
           esac\n\
         done\n\
         if [ -z \"$rec_dir\" ] || [ \"$is_test\" != 1 ]; then\n\
           exec \"$prev\" \"$@\"\n\
         fi\n\
         rec=\"$(mktemp \"$rec_dir/rec.XXXXXX\")\"\n\
         \"$prev\" \"$@\" >\"$rec.stdout\" 2>\"$rec.stderr\"\n\
         rc=$?\n\
         cat \"$rec.stdout\"\n\
         cat \"$rec.stderr\" >&2\n\
         {{\n\
           printf 'KIND=DOC\\n'\n\
           printf 'CRATE=%s\\n' \"$crate\"\n\
           printf 'SRC=%s\\n' \"$src_file\"\n\
           printf 'RC=%s\\n' \"$rc\"\n\
         }} >\"$rec.meta.tmp\"\n\
         mv \"$rec.meta.tmp\" \"$rec.meta\"\n\
         exit \"$rc\"\n",
        sh.display()
    );
    write_executable_script(dir, "rustdoc-wrap.sh", &script)
}

/// Detect the active `rustc` host target triple (e.g. `x86_64-unknown-linux-gnu`)
/// and format any target triple as Cargo's `CARGO_TARGET_<TRIPLE>_RUNNER` env var.
fn host_target_triple() -> Option<String> {
    let out = Command::new("rustc").arg("-vV").output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("host:").map(|v| v.trim().to_owned()))
}

fn target_runner_env_var(triple: &str) -> String {
    let normalized: String = triple
        .chars()
        .map(|c| match c {
            '-' | '.' => '_',
            other => other.to_ascii_uppercase(),
        })
        .collect();
    format!("CARGO_TARGET_{normalized}_RUNNER")
}

fn extract_target_triples(cargo_args: &[String]) -> Vec<String> {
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

/// Temporary directory holding `RUSTC_WORKSPACE_WRAPPER`,
/// `CARGO_TARGET_<TRIPLE>_RUNNER`, and `RUSTDOC` instrumentation wrappers for
/// `cn attest judge-negative`.
pub struct ConfigRecorder {
    dir: tempfile::TempDir,
    wrapper: PathBuf,
    runner: PathBuf,
    rustdoc: PathBuf,
    runner_env_vars: Vec<String>,
}

impl ConfigRecorder {
    pub fn new(cargo_args: &[String]) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let wrapper = write_rustc_wrapper(dir.path(), false)?;
        let runner = write_test_runner_wrapper(dir.path())?;
        let rustdoc = write_rustdoc_wrapper(dir.path())?;
        let runner_env_vars = extract_target_triples(cargo_args)
            .into_iter()
            .map(|t| target_runner_env_var(&t))
            .collect();
        Ok(Self {
            dir,
            wrapper,
            runner,
            rustdoc,
            runner_env_vars,
        })
    }

    pub fn wrapper_path(&self) -> &Path {
        &self.wrapper
    }

    pub fn runner_path(&self) -> &Path {
        &self.runner
    }

    pub fn rustdoc_path(&self) -> &Path {
        &self.rustdoc
    }

    pub fn runner_env_vars(&self) -> &[String] {
        &self.runner_env_vars
    }

    pub fn log_path(&self, tree: &str) -> PathBuf {
        self.dir.path().join(format!("cfg-{tree}.log"))
    }

    pub fn run_dir(&self, tree: &str) -> PathBuf {
        self.dir.path().join(format!("run-{tree}"))
    }
}

/// Read both compile-configuration signatures (`CFG|...`) and workspace
/// binary-to-target mappings (`BIN|...`) logged by [`write_rustc_wrapper`].
pub fn read_config_and_binaries(
    path: &Path,
) -> (BTreeSet<String>, BTreeMap<String, RecordedBinary>) {
    let mut configs = BTreeSet::new();
    let mut bins = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return (configs, bins);
    };
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(rest) = line.strip_prefix("CFG|") {
            configs.insert(rest.to_owned());
        } else if let Some(rest) = line.strip_prefix("BIN|") {
            let parts: Vec<&str> = rest.splitn(6, '|').collect();
            if parts.len() == 6 {
                bins.insert(
                    parts[0].to_owned(),
                    RecordedBinary {
                        is_test: parts[1] == "1",
                        crate_name: parts[2].to_owned(),
                        src_file: parts[3].to_owned(),
                        manifest_dir: parts[4].to_owned(),
                        cwd: parts[5].to_owned(),
                    },
                );
            }
        }
    }
    (configs, bins)
}

/// Read the deduplicated set of compile-configuration signatures logged by
/// [`write_rustc_wrapper`].
pub fn read_config_log(path: &Path) -> BTreeSet<String> {
    read_config_and_binaries(path).0
}

/// Read all isolated test-binary and `rustdoc --test` execution records
/// captured inside `run_dir`.
pub fn read_run_records(run_dir: &Path) -> Vec<RecordedRun> {
    let Ok(entries) = std::fs::read_dir(run_dir) else {
        return vec![];
    };
    let mut meta_files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("meta"))
        .collect();
    meta_files.sort();

    let mut out = Vec::new();
    for meta_path in meta_files {
        let Ok(meta) = std::fs::read_to_string(&meta_path) else {
            continue;
        };
        let Some(stem) = meta_path.to_str().and_then(|s| s.strip_suffix(".meta")) else {
            continue;
        };
        let stdout = std::fs::read_to_string(format!("{stem}.stdout")).unwrap_or_default();
        let stderr = std::fs::read_to_string(format!("{stem}.stderr")).unwrap_or_default();
        let mut kind = "";
        let mut exe = String::new();
        let mut crate_name = String::new();
        let mut src = String::new();
        let mut exit_code: i32 = -1;
        let mut args = Vec::new();
        for line in meta.lines() {
            if let Some(v) = line.strip_prefix("KIND=") {
                kind = match v {
                    "TEST" => "TEST",
                    "DOC" => "DOC",
                    _ => "",
                };
            } else if let Some(v) = line.strip_prefix("EXE=") {
                exe = v.to_owned();
            } else if let Some(v) = line.strip_prefix("CRATE=") {
                crate_name = v.to_owned();
            } else if let Some(v) = line.strip_prefix("SRC=") {
                src = v.to_owned();
            } else if let Some(v) = line.strip_prefix("RC=") {
                if let Ok(code) = v.parse::<i32>() {
                    exit_code = code;
                }
            } else if let Some(v) = line.strip_prefix("ARG=") {
                args.push(v.to_owned());
            }
        }
        match kind {
            "TEST" => out.push(RecordedRun::Test {
                exe,
                exit_code,
                args,
                stdout,
                stderr,
            }),
            "DOC" => out.push(RecordedRun::Doc {
                crate_name,
                src,
                exit_code,
                stdout,
                stderr,
            }),
            _ => {}
        }
    }
    out
}
