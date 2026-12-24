//! Trusted CI orchestration. Git supplies object identities; `prepare-negative`
//! and `attest ci` never execute candidate code. `judge-negative` runs in the
//! unprivileged test job with strict old-code-first ordering (`base_tree` and
//! deletion controls before any candidate compilation or execution), mandatory
//! positive (`head_tree`) controls, and compiler-backed Cargo/Rust inspection.
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use clap::Args;

use super::{AttestCommand, GateArgs, Out};
use crate::{Cli, Result};
use conary_github::attest::ci::{self, cargo_inspect, removal};

#[derive(Args)]
pub struct RevisionArgs {
    #[arg(long)]
    repo: PathBuf,
    #[arg(long)]
    base: String,
    #[arg(long)]
    head: String,
}

#[derive(Args)]
pub struct CallerArgs {
    /// GitHub's caller repository, not a workflow input.
    #[arg(long)]
    repository: String,
    /// GitHub's caller workflow identity, not a workflow input.
    #[arg(long)]
    workflow_ref: String,
    /// The repository's default branch, supplied by GitHub's event.
    #[arg(long)]
    default_branch: String,
}

#[derive(Args)]
pub struct CiArgs {
    #[command(flatten)]
    caller: CallerArgs,
    #[arg(long)]
    repo: PathBuf,
    /// The exact commit checked out by the caller's test jobs.
    #[arg(long)]
    commit: String,
    #[arg(long, requires = "head")]
    base: Option<String>,
    #[arg(long, requires = "base")]
    head: Option<String>,
    /// toJSON(needs) from the caller; names and conclusions go in the hashed log.
    #[arg(long)]
    jobs: String,
    /// Sign the negative job instead of the gate. Missing results fail closed.
    #[arg(long, requires = "base")]
    negative_result: Option<String>,
    /// The caller command whose result the negative job reports.
    #[arg(
        long,
        requires = "negative_result",
        required_if_eq("negative_result", "fail"),
        required_if_eq("negative_result", "pass")
    )]
    negative_check: Option<String>,
    #[command(flatten)]
    out: Out,
}

pub fn prepare(args: &RevisionArgs) -> Result<()> {
    let plan = ci::plan(&args.repo, &args.base, &args.head)?;
    println!("{}", serde_json::to_string(&plan)?);
    Ok(())
}

#[derive(Args)]
pub struct JudgeArgs {
    /// What `prepare-negative` printed.
    #[arg(long)]
    plan: PathBuf,
    /// Git repository holding the planned trees. Required when `--cargo` is set
    /// or `--fail-exit-code 101` is used, and automatically enables
    /// compiler-backed Cargo/Rust verification whenever `Cargo.toml` exists in
    /// `base_tree` or `head_tree`.
    #[arg(long)]
    repo: Option<PathBuf>,
    /// Explicitly require compiler-backed Cargo/Rust negative verification
    /// (`cargo check`, `cargo test --no-run -v`, `--emit=mir`, `--list`, and
    /// `--doc -- --list` across `base_tree`, `negative`, and `head_tree`).
    #[arg(long, requires = "repo")]
    cargo: bool,
    /// Additional Cargo feature/profile/target arguments forwarded to
    /// compiler-backed inspection so it matches `--build`/`--run` (repeatable,
    /// e.g. `--cargo-arg=--all-features`).
    #[arg(long = "cargo-arg")]
    cargo_args: Vec<String>,
    /// Optional build/compile command run on each tree BEFORE `--run`. Must
    /// exit `0`; any nonzero exit fails closed so compilation errors cannot
    /// masquerade as test assertion failures.
    #[arg(long)]
    build: Option<PathBuf>,
    /// Runs the negative command on the tree it's given, exiting 0 where
    /// it passed and one of `--fail-exit-code` (default `1`) where it failed;
    /// anything else attests nothing.
    #[arg(long)]
    run: PathBuf,
    /// Exit codes from `--run` that count as a test failure (repeatable;
    /// defaults to `1`, e.g. pass `101` for `cargo test`). Exit `0` always
    /// means pass; unlisted nonzero codes fail closed as a broken runner.
    #[arg(long = "fail-exit-code", value_parser = clap::value_parser!(i32).range(1..=255))]
    fail_exit_codes: Vec<i32>,
}

/// Parsed per-test execution results from a libtest/rustdoc `--run` invocation.
#[derive(Clone, Debug, Default)]
struct LibtestRun {
    passed: BTreeMap<String, usize>,
    failed: BTreeMap<String, usize>,
    summary_passed: usize,
    summary_failed: usize,
    summary_saw_any: bool,
    reconciliation_error: Option<String>,
    unreconciled_summary: bool,
}

struct TreeExecution {
    passed: bool,
    parsed: Option<LibtestRun>,
    compile_configs: BTreeSet<String>,
}

/// Run the negative command with strict old-code-first ordering (`base_tree`
/// and deletion controls before any candidate compilation or execution),
/// mandatory positive (`head_tree`) controls, and compiler-backed Cargo/Rust
/// inspection when applicable. Prints `none`, `pass`, or `fail`; any violation
/// or ambiguous failure exits nonzero and prints nothing to stdout.
pub fn judge(args: &JudgeArgs) -> Result<()> {
    let fail_codes: &[i32] = if args.fail_exit_codes.is_empty() {
        &[1]
    } else {
        &args.fail_exit_codes
    };
    if fail_codes.contains(&101) && args.build.is_none() {
        return Err(
            "exit code 101 is ambiguous between compilation and test failures (e.g. `cargo test`); pass `--build` to verify compilation separately or wrap `--run` to report only test failures with a dedicated exit code".into(),
        );
    }
    if fail_codes.contains(&101) && args.repo.is_none() {
        return Err(
            "exit code 101 requires `--repo` so Cargo/Rust repositories cannot bypass compiler-backed verification".into(),
        );
    }

    let plan: ci::Plan = serde_json::from_slice(&std::fs::read(&args.plan)?)?;
    ci::oid(&plan.base_tree)?;
    ci::oid(&plan.head_tree)?;
    if let Some(neg) = &plan.tree {
        ci::oid(neg)?;
    }

    let use_cargo = if args.cargo {
        true
    } else if let Some(repo) = &args.repo {
        cargo_inspect::has_cargo_manifests(repo, &plan.base_tree)?
            || cargo_inspect::has_cargo_manifests(repo, &plan.head_tree)?
    } else {
        false
    };

    let cfg_recorder = if use_cargo {
        Some(cargo_inspect::ConfigRecorder::new()?)
    } else {
        None
    };

    let capture_output = fail_codes.contains(&101) || use_cargo;
    let run_tree = |tree: &str| -> Result<TreeExecution> {
        let cfg_wrapper = cfg_recorder.as_ref().map(|r| r.wrapper_path());
        let cfg_log = cfg_recorder.as_ref().map(|r| r.log_path(tree));
        if let Some(log) = &cfg_log {
            let _ = std::fs::remove_file(log);
        }
        if let Some(build) = &args.build {
            eprintln!("building tree {tree}");
            let bstatus = sanitized_command(build, cfg_wrapper, cfg_log.as_deref())
                .arg(tree)
                .stdout(std::io::stderr())
                .status()?;
            if !bstatus.success() {
                return Err(
                    format!("the negative build command failed on tree {tree}: {bstatus}").into(),
                );
            }
        }
        eprintln!("running the negative command on tree {tree}");
        // Its output is never this command's, which is the verdict word.
        let (status, parsed) = if capture_output {
            let output = sanitized_command(&args.run, cfg_wrapper, cfg_log.as_deref())
                .arg(tree)
                .output()?;
            use std::io::Write as _;
            let _ = std::io::stderr().write_all(&output.stdout);
            let _ = std::io::stderr().write_all(&output.stderr);
            let stdout = strip_ansi(&output.stdout);
            let stderr = strip_ansi(&output.stderr);
            if fail_codes.contains(&101) && output.status.code() == Some(101) {
                if output_has_compile_or_runner_failure(&stdout)
                    || output_has_compile_or_runner_failure(&stderr)
                {
                    return Err(format!(
                        "the negative command failed to compile or execute tests on tree {tree} rather than failing at test runtime"
                    )
                    .into());
                }
                if !output_has_test_failure(&stdout) && !output_has_test_failure(&stderr) {
                    return Err(format!(
                        "the negative command exited 101 on tree {tree} without reporting any executed test failure (`test result: FAILED.` with nonzero failed count)"
                    )
                    .into());
                }
            }
            let parsed = parse_libtest_run_output(&stdout, &stderr);
            (output.status, Some(parsed))
        } else {
            let status = sanitized_command(&args.run, cfg_wrapper, cfg_log.as_deref())
                .arg(tree)
                .stdout(std::io::stderr())
                .status()?;
            (status, None)
        };
        let compile_configs = cfg_log
            .as_deref()
            .map(cargo_inspect::read_config_log)
            .unwrap_or_default();
        let passed = match status.code() {
            Some(0) => true,
            Some(code) if fail_codes.contains(&code) => false,
            _ => {
                return Err(
                    format!("the negative command's run broke on tree {tree}: {status}").into(),
                );
            }
        };
        Ok(TreeExecution {
            passed,
            parsed,
            compile_configs,
        })
    };

    let cargo_repo = if use_cargo {
        Some(
            args.repo
                .as_deref()
                .ok_or("--repo is required for Cargo verification")?,
        )
    } else {
        None
    };

    // Always inspect unmodified `base_tree` FIRST (when using Cargo), before
    // any candidate tree (`negative` or `head_tree`) is compiled or executed.
    let base_snap = match cargo_repo {
        Some(repo) if !plan.non_test_paths.is_empty() || !plan.test_paths.is_empty() => Some(
            cargo_inspect::inspect_tree_with_args(repo, &plan.base_tree, &args.cargo_args)?,
        ),
        _ => None,
    };

    let Some(negative_tree) = &plan.tree else {
        let verification = match (cargo_repo, &base_snap) {
            (Some(repo), Some(base)) => {
                let head_snap =
                    cargo_inspect::inspect_tree_with_args(repo, &plan.head_tree, &args.cargo_args)?;
                Some(cargo_inspect::verify_snapshots(
                    &plan, base, None, &head_snap,
                )?)
            }
            _ => None,
        };
        if !plan.non_test_paths.is_empty() || !plan.test_paths.is_empty() {
            let head_exec = run_tree(&plan.head_tree)?;
            if !head_exec.passed {
                return Err(format!(
                    "the negative command failed on the candidate head tree {}; cannot attest `none` when head does not pass",
                    plan.head_tree
                )
                .into());
            }
            if let Some(v) = &verification {
                verify_compile_configs(
                    "head",
                    &head_exec.compile_configs,
                    &v.head_compile_configs,
                )?;
                verify_head_run(v, head_exec.parsed.as_ref())?;
            }
        }
        println!("none");
        return Ok(());
    };

    // Execute old-code controls (`base_tree`, `removed`, `restored[*].control`)
    // and then `negative_tree` BEFORE compiling or executing `head_tree`, so a
    // candidate `build.rs` on `head_tree` can never warm caches for `base_tree`.
    let tree_runs: RefCell<BTreeMap<String, TreeExecution>> = RefCell::new(BTreeMap::new());
    let outcome = removal::judge(
        &plan.base_tree,
        negative_tree,
        plan.judging.as_ref(),
        |tree| {
            let exec = run_tree(tree)?;
            let passed = exec.passed;
            tree_runs.borrow_mut().insert(tree.to_owned(), exec);
            Ok(passed)
        },
    )?;

    if let removal::Outcome::Unsure(why) = outcome {
        return Err(format!("can't tell: {why}").into());
    }

    // Now that all old-code runtime controls have finished cleanly, inspect
    // `negative_tree` and `head_tree` and validate all compiler-backed
    // invariants before accepting either `pass` or `fail`.
    let verification = match (cargo_repo, &base_snap) {
        (Some(repo), Some(base)) => {
            let neg_snap =
                cargo_inspect::inspect_tree_with_args(repo, negative_tree, &args.cargo_args)?;
            let head_snap =
                cargo_inspect::inspect_tree_with_args(repo, &plan.head_tree, &args.cargo_args)?;
            Some(cargo_inspect::verify_snapshots(
                &plan,
                base,
                Some(&neg_snap),
                &head_snap,
            )?)
        }
        _ => None,
    };

    match outcome {
        removal::Outcome::Pass => println!("pass"),
        removal::Outcome::Fail => {
            let head_exec = run_tree(&plan.head_tree)?;
            if !head_exec.passed {
                return Err(format!(
                    "the negative command failed on the candidate head tree {}; a runner that does not pass on head cannot prove a negative failure",
                    plan.head_tree
                )
                .into());
            }
            if let Some(v) = &verification {
                let runs = tree_runs.borrow();
                if let Some(base_exec) = runs.get(&plan.base_tree) {
                    verify_compile_configs(
                        "base",
                        &base_exec.compile_configs,
                        &v.base_compile_configs,
                    )?;
                }
                let neg_exec = runs
                    .get(negative_tree)
                    .ok_or("missing execution record for the signed negative tree")?;
                verify_compile_configs(
                    "negative",
                    &neg_exec.compile_configs,
                    &v.neg_compile_configs,
                )?;
                verify_compile_configs(
                    "head",
                    &head_exec.compile_configs,
                    &v.head_compile_configs,
                )?;
                let head_run = verify_head_run(v, head_exec.parsed.as_ref())?;
                // Always verify execution coverage and failure attribution on
                // the exact signed `negative_tree` (never substituting a
                // restored trial tree's results for the signed tree).
                verify_negative_run(v, neg_exec.parsed.as_ref(), head_run)?;
            }
            println!("fail");
        }
        removal::Outcome::Unsure(_) => unreachable!("handled above"),
    }
    Ok(())
}

fn verify_compile_configs(
    label: &str,
    observed: &BTreeSet<String>,
    expected: &BTreeSet<String>,
) -> Result<()> {
    if expected.is_empty() {
        return Ok(());
    }
    if observed.is_empty() {
        return Err(format!(
            "`--build`/`--run` on {label} recorded no workspace rustc compilations (was `RUSTC_WORKSPACE_WRAPPER` cleared or compilation skipped?); cannot verify Cargo configuration matches inspection"
        )
        .into());
    }
    let mismatches: Vec<&str> = observed
        .iter()
        .filter(|cfg| !expected.contains(*cfg))
        .take(5)
        .map(String::as_str)
        .collect();
    if !mismatches.is_empty() {
        return Err(format!(
            "`--build`/`--run` on {label} compiled with different Cargo/rustc configuration than `cargo_inspect` ([{}]); pass matching `--cargo-arg` flags (e.g. `--cargo-arg=--all-features`)",
            mismatches.join(", ")
        )
        .into());
    }
    Ok(())
}

fn verify_head_run<'a>(
    v: &cargo_inspect::CargoVerification,
    head_run: Option<&'a LibtestRun>,
) -> Result<&'a LibtestRun> {
    let run = head_run.ok_or("missing libtest output from head execution")?;
    if let Some(err) = &run.reconciliation_error {
        return Err(format!("head libtest output failed reconciliation: {err}").into());
    }
    if run.unreconciled_summary {
        return Err(
            "head emitted libtest summary lines without matching `running N tests` sections".into(),
        );
    }
    let expected_total: usize = v.head_active_tests.values().sum();
    if expected_total == 0 && !run.summary_saw_any {
        return Ok(run);
    }
    if !run.summary_saw_any {
        return Err(format!(
            "head produced no libtest summary lines even though `--list` found {expected_total} active test(s)"
        )
        .into());
    }
    if run.summary_passed != expected_total {
        return Err(format!(
            "head executed and passed {} libtest test(s), but `--list` reported {expected_total} active (non-ignored) test(s); refusing incomplete or filtered test execution",
            run.summary_passed
        )
        .into());
    }
    if run.passed != v.head_active_tests {
        let missing: Vec<&str> = v
            .head_active_tests
            .iter()
            .filter(|(k, c)| run.passed.get(*k).copied().unwrap_or(0) < **c)
            .take(5)
            .map(|(k, _)| k.as_str())
            .collect();
        let extra: Vec<&str> = run
            .passed
            .iter()
            .filter(|(k, c)| v.head_active_tests.get(*k).copied().unwrap_or(0) < **c)
            .take(5)
            .map(|(k, _)| k.as_str())
            .collect();
        return Err(format!(
            "head executed test identities do not match compiler-listed active tests (missing: [{}], unexpected: [{}])",
            missing.join(", "),
            extra.join(", ")
        )
        .into());
    }
    Ok(run)
}

fn verify_negative_run(
    v: &cargo_inspect::CargoVerification,
    neg_run: Option<&LibtestRun>,
    head_run: &LibtestRun,
) -> Result<()> {
    let run = neg_run.ok_or("missing libtest output from negative execution")?;
    if let Some(err) = &run.reconciliation_error {
        return Err(format!("negative libtest output failed reconciliation: {err}").into());
    }
    if run.unreconciled_summary {
        return Err(
            "negative emitted libtest summary lines without matching `running N tests` sections"
                .into(),
        );
    }

    // Require libtest failure attribution whenever libtest reported any
    // failure OR no custom `harness = false` target actually changed.
    if !v.has_changed_harness_false || run.summary_failed > 0 {
        if run.failed.is_empty() || run.summary_failed == 0 {
            return Err(
                "negative execution reported no individual libtest failure (`test <name> ... FAILED`); cannot verify which test caught base".into(),
            );
        }
        let caught_also_passed_on_head = run
            .failed
            .keys()
            .any(|name| head_run.passed.get(name).copied().unwrap_or(0) > 0);
        if !caught_also_passed_on_head {
            let names: Vec<&str> = run.failed.keys().take(5).map(String::as_str).collect();
            return Err(format!(
                "no failing negative test ([{}]) executed and passed on head; a regression test must pass on head and fail on base",
                names.join(", ")
            )
            .into());
        }
    }

    // Every active test on the signed `negative_tree` (including newly added
    // tests, modified existing tests, and duplicate test names across targets)
    // must have executed (`ok` or `FAILED`).
    let mut neg_executed: BTreeMap<String, usize> = BTreeMap::new();
    for (k, &c) in &run.passed {
        *neg_executed.entry(k.clone()).or_insert(0) += c;
    }
    for (k, &c) in &run.failed {
        *neg_executed.entry(k.clone()).or_insert(0) += c;
    }
    let unrun: Vec<&str> = v
        .neg_active_tests
        .iter()
        .filter(|(k, needed)| neg_executed.get(*k).copied().unwrap_or(0) < **needed)
        .take(5)
        .map(|(k, _)| k.as_str())
        .collect();
    if !unrun.is_empty() {
        return Err(format!(
            "active test(s) on the signed negative tree did not execute ([{}]); run `cargo test` with `--no-fail-fast` so every test target executes",
            unrun.join(", ")
        )
        .into());
    }
    let extra: Vec<&str> = neg_executed
        .iter()
        .filter(|(k, c)| v.neg_active_tests.get(*k).copied().unwrap_or(0) < **c)
        .take(5)
        .map(|(k, _)| k.as_str())
        .collect();
    if !extra.is_empty() {
        return Err(format!(
            "negative run reported unexpected test execution ([{}]) not listed on the signed negative tree",
            extra.join(", ")
        )
        .into());
    }
    Ok(())
}

fn sanitized_command(
    program: &Path,
    cfg_wrapper: Option<&Path>,
    cfg_log: Option<&Path>,
) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.env_remove("GITHUB_OUTPUT")
        .env_remove("GITHUB_ENV")
        .env_remove("GITHUB_PATH")
        .env_remove("GITHUB_STEP_SUMMARY");
    if let (Some(wrapper), Some(log)) = (cfg_wrapper, cfg_log) {
        match std::env::var("RUSTC_WORKSPACE_WRAPPER") {
            Ok(prev) if !prev.is_empty() => {
                cmd.env("CONARY_PREV_WORKSPACE_WRAPPER", prev);
            }
            _ => {
                cmd.env_remove("CONARY_PREV_WORKSPACE_WRAPPER");
            }
        }
        cmd.env("RUSTC_WORKSPACE_WRAPPER", wrapper);
        cmd.env("CONARY_RUSTC_CONFIG_LOG", log);
    }
    cmd
}

fn strip_ansi(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            clean.push(c);
        }
    }
    clean
}

/// Detect rustc/rustdoc/Cargo compilation or runner-launch errors (including
/// doctest compilation failures and missing target runners) in ANSI-stripped
/// command output.
fn output_has_compile_or_runner_failure(clean: &str) -> bool {
    clean.contains("Couldn't compile the test")
        || clean.contains("Couldn't run the test")
        || clean.contains("Couldn't generate the test")
        || clean.contains("error: could not compile ")
        || clean.contains("error: failed to compile ")
        || clean.contains("error: aborting due to ")
        || clean.contains("could not execute process")
        || clean.contains("never executed")
}

/// Require affirmative evidence that at least one test executed and failed
/// (matching libtest/rustdoc's `test result: FAILED. X passed; Y failed;`
/// summary with `Y >= 1`).
fn output_has_test_failure(clean: &str) -> bool {
    clean.lines().any(|line| {
        let Some(rest) = line.trim().strip_prefix("test result: FAILED.") else {
            return false;
        };
        rest.split(';').any(|part| {
            let mut words = part.split_whitespace();
            matches!(
                (words.next().and_then(|n| n.parse::<usize>().ok()), words.next()),
                (Some(n), Some("failed")) if n > 0
            )
        })
    })
}

enum SectionState {
    Idle,
    Running {
        expected: usize,
        passed: usize,
        failed: usize,
        ignored: usize,
    },
    InFailures {
        expected: usize,
        passed: usize,
        failed: usize,
        ignored: usize,
    },
}

fn parse_running_header(line: &str) -> Option<usize> {
    let rest = line.strip_prefix("running ")?;
    let mut words = rest.split_whitespace();
    let count: usize = words.next()?.parse().ok()?;
    let unit = words.next()?;
    if matches!(unit, "test" | "tests") && words.next().is_none() {
        Some(count)
    } else {
        None
    }
}

fn parse_summary_counts(rest: &str) -> (usize, usize, usize) {
    let (mut passed, mut failed, mut ignored) = (0usize, 0usize, 0usize);
    for part in rest.split(';') {
        let mut words = part.split_whitespace();
        if let (Some(n), Some(kind)) = (
            words.next().and_then(|s| s.parse::<usize>().ok()),
            words.next(),
        ) {
            match kind {
                "passed" => passed = passed.saturating_add(n),
                "failed" => failed = failed.saturating_add(n),
                "ignored" => ignored = ignored.saturating_add(n),
                _ => {}
            }
        }
    }
    (passed, failed, ignored)
}

/// Parse libtest/rustdoc output using a strict section state machine so
/// captured test stdout inside `failures:` blocks (e.g. a failing test
/// printing `test second ... ok`) is ignored and every section reconciles
/// `(passed, failed, ignored)` against its `running N tests` header and
/// `test result:` summary.
fn parse_libtest_run_output(stdout: &str, stderr: &str) -> LibtestRun {
    let mut out = parse_libtest_stream(stdout);
    if !out.summary_saw_any && out.passed.is_empty() && out.failed.is_empty() {
        out = parse_libtest_stream(stderr);
    }
    out
}

fn parse_libtest_stream(stream: &str) -> LibtestRun {
    let mut out = LibtestRun::default();
    let mut state = SectionState::Idle;
    for line in stream.lines() {
        let trimmed = line.trim();
        let summary_rest = trimmed
            .strip_prefix("test result: ok.")
            .or_else(|| trimmed.strip_prefix("test result: FAILED."));

        match &mut state {
            SectionState::Idle => {
                if let Some(expected) = parse_running_header(trimmed) {
                    state = SectionState::Running {
                        expected,
                        passed: 0,
                        failed: 0,
                        ignored: 0,
                    };
                } else if let Some(rest) = summary_rest {
                    let (s_passed, s_failed, _) = parse_summary_counts(rest);
                    out.summary_saw_any = true;
                    out.summary_passed = out.summary_passed.saturating_add(s_passed);
                    out.summary_failed = out.summary_failed.saturating_add(s_failed);
                    out.unreconciled_summary = true;
                }
            }
            SectionState::Running {
                expected,
                passed,
                failed,
                ignored,
            } => {
                if trimmed == "failures:" {
                    state = SectionState::InFailures {
                        expected: *expected,
                        passed: *passed,
                        failed: *failed,
                        ignored: *ignored,
                    };
                    continue;
                }
                if let Some(rest) = summary_rest {
                    let (s_passed, s_failed, s_ignored) = parse_summary_counts(rest);
                    out.summary_saw_any = true;
                    out.summary_passed = out.summary_passed.saturating_add(s_passed);
                    out.summary_failed = out.summary_failed.saturating_add(s_failed);
                    if s_passed != *passed
                        || s_failed != *failed
                        || s_ignored != *ignored
                        || s_passed + s_failed + s_ignored != *expected
                    {
                        out.reconciliation_error.get_or_insert_with(|| {
                            format!(
                                "section expected {expected} tests (observed {passed} ok, {failed} failed, {ignored} ignored) vs summary ({s_passed} passed, {s_failed} failed, {s_ignored} ignored)"
                            )
                        });
                    }
                    state = SectionState::Idle;
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("test ")
                    && let Some((raw_name, status)) = rest.rsplit_once(" ... ")
                {
                    let status = status.trim();
                    let raw_name = raw_name
                        .strip_suffix(" - should panic")
                        .unwrap_or(raw_name)
                        .trim();
                    let norm_name = normalize_libtest_name(raw_name);
                    if status == "ok" {
                        *passed += 1;
                        *out.passed.entry(norm_name).or_insert(0) += 1;
                    } else if status == "FAILED" {
                        *failed += 1;
                        *out.failed.entry(norm_name).or_insert(0) += 1;
                    } else if status == "ignored" || status.starts_with("ignored,") {
                        *ignored += 1;
                    }
                }
            }
            SectionState::InFailures {
                expected,
                passed,
                failed,
                ignored,
            } => {
                if let Some(rest) = summary_rest {
                    let (s_passed, s_failed, s_ignored) = parse_summary_counts(rest);
                    out.summary_saw_any = true;
                    out.summary_passed = out.summary_passed.saturating_add(s_passed);
                    out.summary_failed = out.summary_failed.saturating_add(s_failed);
                    if s_passed != *passed
                        || s_failed != *failed
                        || s_ignored != *ignored
                        || s_passed + s_failed + s_ignored != *expected
                    {
                        out.reconciliation_error.get_or_insert_with(|| {
                            format!(
                                "section expected {expected} tests (observed {passed} ok, {failed} failed, {ignored} ignored) vs summary ({s_passed} passed, {s_failed} failed, {s_ignored} ignored)"
                            )
                        });
                    }
                    state = SectionState::Idle;
                }
            }
        }
    }
    if !matches!(state, SectionState::Idle) {
        out.reconciliation_error
            .get_or_insert_with(|| "unterminated libtest `running N tests` section".to_owned());
    }
    out
}

fn normalize_libtest_name(raw: &str) -> String {
    let trimmed = raw
        .strip_suffix(" - compile")
        .or_else(|| raw.strip_suffix(" - compile fail"))
        .unwrap_or(raw);
    if let Some((file_part, tail)) = trimmed.split_once(" - ")
        && tail.ends_with(')')
        && let Some((item_part, line_part)) = tail
            .rsplit_once(" (line ")
            .or_else(|| tail.strip_prefix("(line ").map(|line_tail| ("", line_tail)))
        && line_part[..line_part.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_digit())
    {
        return cargo_inspect::doctest_display_key(file_part.trim(), item_part.trim());
    }
    raw.to_owned()
}

pub fn attest(cli: &Cli, args: &CiArgs) -> Result<()> {
    ci::trusted_caller(
        &args.repo,
        &args.commit,
        &args.caller.repository,
        &args.caller.workflow_ref,
        &args.caller.default_branch,
    )?;
    let (result, summary) = ci::summary(&args.jobs)?;
    let tree = ci::tree(&args.repo, &args.commit, args.head.as_deref())?;
    let command = if let (Some(base), Some(head)) = (&args.base, &args.head) {
        let rev = RevisionArgs {
            repo: args.repo.clone(),
            base: base.clone(),
            head: head.clone(),
        };
        let plan = ci::plan(&rev.repo, &rev.base, &rev.head)?;
        if let Some(negative_result) = &args.negative_result {
            if negative_result.is_empty() || result != super::Gate::Pass {
                return Err("negative execution must have completed successfully".into());
            }
            let result = match (plan.tree.is_some(), negative_result.as_str()) {
                (false, "none") => super::Negative::None,
                (true, "fail") => super::Negative::Fail,
                (true, "pass") => super::Negative::Pass,
                _ => {
                    return Err(
                        "negative execution did not report a result matching its tree".into(),
                    );
                }
            };
            AttestCommand::Negative {
                base: plan.base,
                head: head.clone(),
                result: result.word().to_owned(),
                error: None,
                tree: plan.tree,
                tests: plan.tests,
                checks: if result == super::Negative::None {
                    vec![]
                } else {
                    vec![
                        args.negative_check
                            .clone()
                            .ok_or("negative needs its test command")?,
                    ]
                },
                skipped: vec![],
                unrun: vec![],
                out: copy_out(&args.out),
            }
        } else {
            AttestCommand::Revision {
                base: plan.base,
                head: head.clone(),
                gate: GateArgs {
                    result: result.word().to_owned(),
                    error: None,
                    tree,
                    skipped: vec![],
                },
                out: copy_out(&args.out),
            }
        }
    } else {
        AttestCommand::Commit {
            commit: args.commit.clone(),
            gate: GateArgs {
                result: result.word().to_owned(),
                error: None,
                tree,
                skipped: vec![],
            },
            out: copy_out(&args.out),
        }
    };
    std::fs::write(&args.out.log, format!("{summary}\n"))?;
    super::run(cli, &command)
}

fn copy_out(out: &Out) -> Out {
    Out {
        log: out.log.clone(),
        log_artifact: out.log_artifact.clone(),
        out: out.out.clone(),
        sign: out.sign,
    }
}
