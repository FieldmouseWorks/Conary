//! Isolated in-memory IPC recorder and `__conary-wrap` shim dispatcher for
//! `cn attest judge-negative`.
//!
//! Instead of writing `.stdout`/`.stderr`/`.meta` files to disk or redirecting
//! candidate test stdout to a regular file, `IpcRecorder` listens on a private
//! Unix domain socket, verifies every peer with `SO_PEERCRED` (`uid == euid`
//! and `/proc/<pid>/exe == current_exe()`), and stores every compile-config,
//! binary BLAKE3 hash, and piped test/doctest run strictly in memory.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};

use crate::Result;
use conary_github::attest::ci::cargo_inspect::{
    extract_target_triples, hash_file_blake3, parse_rustc_invocation, target_runner_env_var,
};

const MAX_IPC_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Workspace binary compiled during `--build`/`--run` on one specific tree,
/// bound by exact BLAKE3 hashes of its executable, source file, and manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RecordedBinary {
    pub exe_stem: String,
    pub exe_hash: String,
    pub crate_name: String,
    pub is_test: bool,
    pub src_file: String,
    pub src_hash: String,
    pub manifest_dir: String,
    pub manifest_hash: String,
    pub cwd: String,
    pub dep_hashes: BTreeMap<String, String>,
}

/// One isolated process execution captured over anonymous pipes and IPC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum RecordedRun {
    Test {
        exe: String,
        exe_hash: String,
        exit_code: i32,
        args: Vec<String>,
        stdout: String,
        stderr: String,
    },
    Doc {
        crate_name: String,
        src: String,
        src_hash: String,
        manifest_dir: String,
        manifest_hash: String,
        exit_code: i32,
        stdout: String,
        stderr: String,
    },
}

/// All in-memory events collected for a single materialized tree's
/// `--build` + `--run`.
#[derive(Clone, Debug, Default)]
pub(super) struct RecordedTree {
    pub compile_configs: BTreeSet<String>,
    pub bins: Vec<RecordedBinary>,
    pub runs: Vec<RecordedRun>,
}

#[derive(Serialize, Deserialize)]
enum IpcEvent {
    Rustc {
        cfg_sig: String,
        bin: Option<RecordedBinary>,
    },
    Run(RecordedRun),
}

#[derive(Serialize, Deserialize)]
struct IpcEnvelope {
    token: String,
    tree: String,
    event: IpcEvent,
}

/// Private in-memory IPC recorder backed by a read-only (`0500`) shim
/// directory and a `SO_PEERCRED`-verified Unix domain socket.
pub(super) struct IpcRecorder {
    dir: tempfile::TempDir,
    sock_path: PathBuf,
    token: String,
    rustc_shim: PathBuf,
    runner_shims: Vec<(String, String, PathBuf)>,
    rustdoc_shim: PathBuf,
    active_tree: Arc<Mutex<Option<String>>>,
    records: Arc<Mutex<BTreeMap<String, RecordedTree>>>,
    stop: Arc<AtomicBool>,
    listener_thread: Option<JoinHandle<()>>,
}

impl IpcRecorder {
    pub(super) fn new(cargo_args: &[String]) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;

        let my_exe = std::fs::canonicalize(std::env::current_exe()?)?;
        let token = random_hex_token()?;
        let sock_path = dir.path().join("ipc.sock");
        let listener = UnixListener::bind(&sock_path)?;
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;

        let rustc_shim = write_shim(dir.path(), "rustc-wrap.sh", &my_exe, "rustc", None)?;
        let rustdoc_shim = write_shim(dir.path(), "rustdoc-wrap.sh", &my_exe, "rustdoc", None)?;

        let mut runner_shims = Vec::new();
        for (idx, t) in extract_target_triples(cargo_args).into_iter().enumerate() {
            let env_var = target_runner_env_var(&t);
            let shim = write_shim(
                dir.path(),
                &format!("runner-wrap-{idx}.sh"),
                &my_exe,
                "runner",
                Some(&t),
            )?;
            runner_shims.push((t, env_var, shim));
        }

        // Lock the directory to read+execute (`0500`) so no candidate process
        // can create, replace, or unlink wrappers or the socket.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500))?;

        let active_tree: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let records: Arc<Mutex<BTreeMap<String, RecordedTree>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let t_active = Arc::clone(&active_tree);
        let t_records = Arc::clone(&records);
        let t_stop = Arc::clone(&stop);
        let t_token = token.clone();
        let t_exe = my_exe;
        let listener_thread = std::thread::spawn(move || {
            let my_uid = rustix::process::geteuid();
            for incoming in listener.incoming() {
                if t_stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = incoming else {
                    continue;
                };
                if !verify_peer_is_cn(&stream, my_uid, &t_exe) {
                    continue;
                }
                let mut buf = Vec::new();
                if Read::by_ref(&mut stream)
                    .take((MAX_IPC_FRAME_BYTES + 1) as u64)
                    .read_to_end(&mut buf)
                    .is_err()
                    || buf.len() > MAX_IPC_FRAME_BYTES
                {
                    continue;
                }
                let Ok(env) = serde_json::from_slice::<IpcEnvelope>(&buf) else {
                    continue;
                };
                if env.token != t_token {
                    continue;
                }
                let allowed_tree = t_active.lock().ok().and_then(|g| g.clone());
                if allowed_tree.as_deref() != Some(env.tree.as_str()) {
                    continue;
                }
                if let Ok(mut map) = t_records.lock() {
                    let entry = map.entry(env.tree).or_default();
                    match env.event {
                        IpcEvent::Rustc { cfg_sig, bin } => {
                            if !cfg_sig.is_empty() {
                                entry.compile_configs.insert(cfg_sig);
                            }
                            if let Some(b) = bin {
                                entry.bins.push(b);
                            }
                        }
                        IpcEvent::Run(run) => {
                            entry.runs.push(run);
                        }
                    }
                }
                let _ = stream.write_all(b"\x01");
            }
        });

        Ok(Self {
            dir,
            sock_path,
            token,
            rustc_shim,
            runner_shims,
            rustdoc_shim,
            active_tree,
            records,
            stop,
            listener_thread: Some(listener_thread),
        })
    }

    pub(super) fn begin_tree(&self, tree: &str) {
        if let Ok(mut map) = self.records.lock() {
            map.remove(tree);
        }
        if let Ok(mut active) = self.active_tree.lock() {
            *active = Some(tree.to_owned());
        }
    }

    pub(super) fn finish_tree(&self, tree: &str) -> RecordedTree {
        if let Ok(mut active) = self.active_tree.lock() {
            *active = None;
        }
        self.records
            .lock()
            .ok()
            .and_then(|mut m| m.remove(tree))
            .unwrap_or_default()
    }

    pub(super) fn sock_path(&self) -> &Path {
        &self.sock_path
    }

    pub(super) fn token(&self) -> &str {
        &self.token
    }

    pub(super) fn rustc_shim(&self) -> &Path {
        &self.rustc_shim
    }

    pub(super) fn rustdoc_shim(&self) -> &Path {
        &self.rustdoc_shim
    }

    pub(super) fn runner_shims(&self) -> &[(String, String, PathBuf)] {
        &self.runner_shims
    }
}

impl Drop for IpcRecorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.sock_path);
        if let Some(handle) = self.listener_thread.take() {
            let _ = handle.join();
        }
        let _ = std::fs::set_permissions(self.dir.path(), std::fs::Permissions::from_mode(0o700));
    }
}

fn verify_peer_is_cn(
    stream: &UnixStream,
    expected_uid: rustix::process::Uid,
    expected_exe: &Path,
) -> bool {
    let Ok(cred) = rustix::net::sockopt::socket_peercred(stream) else {
        return false;
    };
    if cred.uid != expected_uid {
        return false;
    }
    let pid = cred.pid.as_raw_nonzero().get();
    let Ok(peer_exe) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
        return false;
    };
    std::fs::canonicalize(peer_exe).is_ok_and(|c| c == expected_exe)
}

fn random_hex_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    let mut f = std::fs::File::open("/dev/urandom")?;
    f.read_exact(&mut bytes)?;
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

fn find_sh() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("sh"))
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("/bin/sh"))
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn write_shim(
    dir: &Path,
    name: &str,
    cn_exe: &Path,
    mode: &str,
    extra_arg: Option<&str>,
) -> Result<PathBuf> {
    let sh = find_sh();
    let extra = extra_arg
        .map(|a| format!(" {}", sh_quote(a)))
        .unwrap_or_default();
    let content = format!(
        "#!{}\nexec {} __conary-wrap {}{} \"$@\"\n",
        sh.display(),
        sh_quote(&cn_exe.to_string_lossy()),
        mode,
        extra,
    );
    let tmp = dir.join(format!("{name}.tmp"));
    let final_path = dir.join(name);
    std::fs::write(&tmp, content)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o500))?;
    std::fs::rename(&tmp, &final_path)?;
    Ok(final_path)
}

fn collect_rustc_dep_hashes(dep_file: &Path, cwd: &Path, out: &mut BTreeMap<String, String>) {
    let Ok(content) = std::fs::read_to_string(dep_file) else {
        return;
    };
    let canon_cwd = std::fs::canonicalize(cwd).ok();
    for line in content.lines() {
        let Some((_, rhs)) = line.split_once(": ") else {
            continue;
        };
        let mut cur = String::new();
        let mut chars = rhs.chars().peekable();
        let mut tokens = Vec::new();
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
        for tok in tokens {
            let p = Path::new(&tok);
            let full = if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.join(p)
            };
            let rel = if !p.is_absolute() {
                tok.replace('\\', "/")
            } else if let Some(ref c) = canon_cwd
                && let Ok(canon_full) = std::fs::canonicalize(&full)
                && let Ok(r) = canon_full.strip_prefix(c)
            {
                r.to_string_lossy().replace('\\', "/")
            } else {
                continue;
            };
            if full.is_file()
                && let Some(h) = hash_file_blake3(&full)
            {
                out.insert(rel, h);
            }
        }
    }
}

/// Entrypoint invoked at the very start of `cn::main()` before `clap` parses
/// CLI arguments. Returns `Some(code)` when invoked via `__conary-wrap`.
pub(crate) fn maybe_run_wrapper() -> Option<ExitCode> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("__conary-wrap") {
        return None;
    }
    let code = match args.get(2).map(String::as_str) {
        Some("rustc") => run_rustc_wrapper(&args[3..]),
        Some("runner") => run_test_runner_wrapper(&args[3..]),
        Some("rustdoc") => run_rustdoc_wrapper(&args[3..]),
        _ => 1,
    };
    Some(ExitCode::from(code.clamp(0, 255) as u8))
}

fn strip_conary_ipc_env(cmd: &mut Command, strip_all_wrappers: bool) {
    cmd.env_remove("CONARY_IPC_SOCK")
        .env_remove("CONARY_IPC_TOKEN")
        .env_remove("CONARY_IPC_TREE")
        .env_remove("CONARY_PREV_WORKSPACE_WRAPPER")
        .env_remove("CONARY_PREV_RUSTDOC");
    if strip_all_wrappers {
        cmd.env_remove("CONARY_PREV_TEST_RUNNER_JSON")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("RUSTDOC");
        for (k, _) in std::env::vars() {
            if k.starts_with("CONARY_")
                || (k.starts_with("CARGO_TARGET_") && k.ends_with("_RUNNER"))
            {
                cmd.env_remove(&k);
            }
        }
    }
}

fn send_ipc_event(sock: &str, token: &str, tree: &str, event: IpcEvent) {
    if sock.is_empty() || token.is_empty() || tree.is_empty() {
        return;
    }
    let Ok(payload) = serde_json::to_vec(&IpcEnvelope {
        token: token.to_owned(),
        tree: tree.to_owned(),
        event,
    }) else {
        return;
    };
    let Ok(mut stream) = UnixStream::connect(sock) else {
        return;
    };
    if stream.write_all(&payload).is_err() {
        return;
    }
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut ack = [0u8; 1];
    let _ = stream.read_exact(&mut ack);
}

fn run_rustc_wrapper(args: &[String]) -> i32 {
    let Some(rustc_bin) = args.first() else {
        return 1;
    };
    let rustc_args = &args[1..];
    let inv = parse_rustc_invocation(rustc_args);
    let sock = std::env::var("CONARY_IPC_SOCK").unwrap_or_default();
    let token = std::env::var("CONARY_IPC_TOKEN").unwrap_or_default();
    let tree = std::env::var("CONARY_IPC_TREE").unwrap_or_default();
    let prev = std::env::var("CONARY_PREV_WORKSPACE_WRAPPER").unwrap_or_default();
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut cmd = if !prev.is_empty() {
        let mut c = Command::new(&prev);
        c.arg(rustc_bin).args(rustc_args);
        c
    } else {
        let mut c = Command::new(rustc_bin);
        c.args(rustc_args);
        c
    };
    strip_conary_ipc_env(&mut cmd, false);

    let rc = match cmd.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("cn wrapper failed to run rustc: {e}");
            return 127;
        }
    };

    if rc == 0 && !inv.cfg_sig.is_empty() {
        let src_hash = if !inv.src_file.is_empty() {
            hash_file_blake3(Path::new(&inv.src_file)).unwrap_or_default()
        } else {
            String::new()
        };
        let manifest_hash = if !manifest_dir.is_empty() {
            hash_file_blake3(&Path::new(&manifest_dir).join("Cargo.toml")).unwrap_or_default()
        } else {
            String::new()
        };
        let bin = if !inv.extra_filename.is_empty() {
            let exe_stem = format!("{}{}", inv.crate_name, inv.extra_filename);
            let exe_hash = if !inv.out_dir.is_empty() {
                let direct = Path::new(&inv.out_dir).join(&exe_stem);
                hash_file_blake3(&direct).or_else(|| {
                    hash_file_blake3(&Path::new(&inv.out_dir).join(format!("{exe_stem}.exe")))
                })
            } else {
                None
            }
            .unwrap_or_default();
            let mut dep_hashes = BTreeMap::new();
            if !inv.out_dir.is_empty() {
                for cand in [
                    Path::new(&inv.out_dir).join(format!("{exe_stem}.d")),
                    Path::new(&inv.out_dir).join(format!("lib{exe_stem}.d")),
                ] {
                    if cand.is_file() {
                        collect_rustc_dep_hashes(&cand, Path::new(&cwd), &mut dep_hashes);
                    }
                }
            }
            Some(RecordedBinary {
                exe_stem,
                exe_hash,
                crate_name: inv.crate_name,
                is_test: inv.is_test,
                src_file: inv.src_file,
                src_hash,
                manifest_dir,
                manifest_hash,
                cwd,
                dep_hashes,
            })
        } else {
            None
        };
        send_ipc_event(
            &sock,
            &token,
            &tree,
            IpcEvent::Rustc {
                cfg_sig: inv.cfg_sig,
                bin,
            },
        );
    }

    rc
}

fn run_piped_and_tee(cmd: &mut Command) -> (i32, String, String) {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("could not execute process `{:?}`: {e}\n", cmd.get_program());
            let _ = std::io::stderr().write_all(msg.as_bytes());
            return (127, String::new(), msg);
        }
    };
    let mut child_out = child.stdout.take();
    let mut child_err = child.stderr.take();

    let (out_bytes, err_bytes) = std::thread::scope(|s| {
        let t_out = s.spawn(move || -> Vec<u8> {
            let mut all = Vec::new();
            let mut buf = [0u8; 8192];
            if let Some(mut r) = child_out.take() {
                let mut stdout = std::io::stdout();
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let _ = stdout.write_all(&buf[..n]);
                    let _ = stdout.flush();
                    all.extend_from_slice(&buf[..n]);
                }
            }
            all
        });
        let t_err = s.spawn(move || -> Vec<u8> {
            let mut all = Vec::new();
            let mut buf = [0u8; 8192];
            if let Some(mut r) = child_err.take() {
                let mut stderr = std::io::stderr();
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let _ = stderr.write_all(&buf[..n]);
                    let _ = stderr.flush();
                    all.extend_from_slice(&buf[..n]);
                }
            }
            all
        });
        (
            t_out.join().unwrap_or_default(),
            t_err.join().unwrap_or_default(),
        )
    });

    let rc = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
    (
        rc,
        String::from_utf8_lossy(&out_bytes).into_owned(),
        String::from_utf8_lossy(&err_bytes).into_owned(),
    )
}

fn run_test_runner_wrapper(args: &[String]) -> i32 {
    let exe = args.first();
    let (triple, exe, rest) = match args {
        [triple, exe, rest @ ..] => (triple.as_str(), exe, rest),
        _ => match exe {
            Some(e) => ("", e, &args[1..]),
            None => return 1,
        },
    };
    let sock = std::env::var("CONARY_IPC_SOCK").unwrap_or_default();
    let token = std::env::var("CONARY_IPC_TOKEN").unwrap_or_default();
    let tree = std::env::var("CONARY_IPC_TREE").unwrap_or_default();
    let prev_map: BTreeMap<String, Vec<String>> = std::env::var("CONARY_PREV_TEST_RUNNER_JSON")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let prev_argv: Vec<String> = prev_map.get(triple).cloned().unwrap_or_default();

    let exe_hash = hash_file_blake3(Path::new(exe)).unwrap_or_default();

    let mut cmd = if !prev_argv.is_empty() {
        let mut c = Command::new(&prev_argv[0]);
        c.args(&prev_argv[1..]).arg(exe).args(rest);
        c
    } else {
        let mut c = Command::new(exe);
        c.args(rest);
        c
    };
    strip_conary_ipc_env(&mut cmd, true);

    if sock.is_empty() {
        return match cmd.status() {
            Ok(s) => s.code().unwrap_or(1),
            Err(e) => {
                eprintln!("could not execute process `{exe}`: {e}");
                127
            }
        };
    }

    let (exit_code, stdout, stderr) = run_piped_and_tee(&mut cmd);
    send_ipc_event(
        &sock,
        &token,
        &tree,
        IpcEvent::Run(RecordedRun::Test {
            exe: exe.clone(),
            exe_hash,
            exit_code,
            args: rest.to_vec(),
            stdout,
            stderr,
        }),
    );
    exit_code
}

fn run_rustdoc_wrapper(args: &[String]) -> i32 {
    let sock = std::env::var("CONARY_IPC_SOCK").unwrap_or_default();
    let token = std::env::var("CONARY_IPC_TOKEN").unwrap_or_default();
    let tree = std::env::var("CONARY_IPC_TREE").unwrap_or_default();
    let prev = std::env::var("CONARY_PREV_RUSTDOC")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "rustdoc".to_owned());
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();

    let mut is_test = false;
    let mut crate_name = String::new();
    let mut src_file = String::new();
    let mut expect: Option<&str> = None;
    for arg in args {
        if let Some(kind) = expect.take() {
            if kind == "crate" {
                crate_name = arg.clone();
            }
            continue;
        }
        if arg == "--test" {
            is_test = true;
        } else if arg == "--crate-name" {
            expect = Some("crate");
        } else if let Some(v) = arg.strip_prefix("--crate-name=") {
            crate_name = v.to_owned();
        } else if matches!(
            arg.as_str(),
            "--edition"
                | "--crate-type"
                | "--color"
                | "--test-run-directory"
                | "--test-runtool"
                | "--test-runtool-arg"
                | "--test-args"
                | "--extern"
                | "--error-format"
                | "--json"
                | "--check-cfg"
                | "--cfg"
                | "-L"
                | "-C"
                | "--codegen"
                | "-Z"
                | "-A"
                | "-W"
                | "-D"
                | "-F"
                | "--target"
                | "--out-dir"
                | "--sysroot"
        ) {
            expect = Some("skip");
        } else if !arg.starts_with('-') && arg.ends_with(".rs") && src_file.is_empty() {
            src_file = arg.clone();
        }
    }

    let src_hash = if !src_file.is_empty() {
        hash_file_blake3(Path::new(&src_file)).unwrap_or_default()
    } else {
        String::new()
    };
    let manifest_hash = if !manifest_dir.is_empty() {
        hash_file_blake3(&Path::new(&manifest_dir).join("Cargo.toml")).unwrap_or_default()
    } else {
        String::new()
    };

    let mut cmd = Command::new(&prev);
    cmd.args(args);
    // Strip CONARY_IPC_* so rustdoc's `--test-runtool` does not emit bogus
    // workspace-test IPC events, while preserving CONARY_PREV_TEST_RUNNER_JSON
    // so `.cargo/config.toml` runners still wrap doctest binaries.
    strip_conary_ipc_env(&mut cmd, false);

    if sock.is_empty() || !is_test {
        return match cmd.status() {
            Ok(s) => s.code().unwrap_or(1),
            Err(e) => {
                eprintln!("could not execute rustdoc `{prev}`: {e}");
                127
            }
        };
    }

    let (exit_code, stdout, stderr) = run_piped_and_tee(&mut cmd);
    send_ipc_event(
        &sock,
        &token,
        &tree,
        IpcEvent::Run(RecordedRun::Doc {
            crate_name,
            src: src_file,
            src_hash,
            manifest_dir,
            manifest_hash,
            exit_code,
            stdout,
            stderr,
        }),
    );
    exit_code
}
