//! Trusted CI orchestration. Git supplies object identities; `prepare-negative`
//! and `attest ci` never execute candidate code. `judge-negative` runs in the
//! unprivileged test job with strict old-code-first ordering (`base_tree` and
//! deletion controls before any candidate compilation or execution), mandatory
//! positive (`head_tree`) controls, and compiler-backed Cargo/Rust inspection.
use std::cell::RefCell;
use std::collections::BTreeMap;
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
    /// Git repository holding the planned trees. Required when `--cargo` is set,
    /// and automatically enables compiler-backed Cargo/Rust verification whenever
    /// `Cargo.toml` exists in `base_tree` or `head_tree`.
    #[arg(long)]
    repo: Option<PathBuf>,
    /// Explicitly require compiler-backed Cargo/Rust negative verification
    /// (`cargo check`, `cargo test --no-run -v`, `--emit=mir`, `--list`, and
    /// `--doc -- --list` across `base_tree`, `negative`, and `head_tree`).
    #[arg(long, requires = "repo")]
    cargo: bool,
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

    if plan.tree.is_none()
        && fail_codes.contains(&101)
        && args.repo.is_none()
        && (!plan.non_test_paths.is_empty() || !plan.test_paths.is_empty())
    {
        return Err(
            "cannot verify a Cargo `none` plan without `--repo`; pass `--repo` so compiler-backed inspection can prove no tests were added or modified outside dedicated test paths".into(),
        );
    }

    let capture_output = fail_codes.contains(&101) || use_cargo;
    let run_tree = |tree: &str| -> Result<(bool, Option<LibtestRun>)> {
        if let Some(build) = &args.build {
            eprintln!("building tree {tree}");
            let bstatus = sanitized_command(build)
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
            let output = sanitized_command(&args.run).arg(tree).output()?;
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
            let status = sanitized_command(&args.run)
                .arg(tree)
                .stdout(std::io::stderr())
                .status()?;
            (status, None)
        };
        match status.code() {
            Some(0) => Ok((true, parsed)),
            Some(code) if fail_codes.contains(&code) => Ok((false, parsed)),
            _ => Err(format!("the negative command's run broke on tree {tree}: {status}").into()),
        }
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
        Some(repo) if !plan.non_test_paths.is_empty() || !plan.test_paths.is_empty() => {
            Some(cargo_inspect::inspect_tree(repo, &plan.base_tree)?)
        }
        _ => None,
    };

    let Some(negative_tree) = &plan.tree else {
        let verification = match (cargo_repo, &base_snap) {
            (Some(repo), Some(base)) => {
                let head_snap = cargo_inspect::inspect_tree(repo, &plan.head_tree)?;
                Some(cargo_inspect::verify_snapshots(
                    &plan, base, None, &head_snap,
                )?)
            }
            _ => None,
        };
        if !plan.non_test_paths.is_empty() || !plan.test_paths.is_empty() {
            let (head_passed, head_run) = run_tree(&plan.head_tree)?;
            if !head_passed {
                return Err(format!(
                    "the negative command failed on the candidate head tree {}; cannot attest `none` when head does not pass",
                    plan.head_tree
                )
                .into());
            }
            if let Some(v) = &verification {
                verify_head_run(v, head_run.as_ref())?;
            }
        }
        println!("none");
        return Ok(());
    };

    // Execute old-code controls (`base_tree`, `removed`, `restored[*].control`)
    // and then `negative_tree` BEFORE compiling or executing `head_tree`, so a
    // candidate `build.rs` on `head_tree` can never warm caches for `base_tree`.
    let tree_runs: RefCell<BTreeMap<String, (bool, Option<LibtestRun>)>> =
        RefCell::new(BTreeMap::new());
    let outcome = removal::judge(
        &plan.base_tree,
        negative_tree,
        plan.judging.as_ref(),
        |tree| {
            let (passed, parsed) = run_tree(tree)?;
            tree_runs
                .borrow_mut()
                .insert(tree.to_owned(), (passed, parsed));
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
            let neg_snap = cargo_inspect::inspect_tree(repo, negative_tree)?;
            let head_snap = cargo_inspect::inspect_tree(repo, &plan.head_tree)?;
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
            let (head_passed, head_run) = run_tree(&plan.head_tree)?;
            if !head_passed {
                return Err(format!(
                    "the negative command failed on the candidate head tree {}; a runner that does not pass on head cannot prove a negative failure",
                    plan.head_tree
                )
                .into());
            }
            if let Some(v) = &verification {
                let head_run = verify_head_run(v, head_run.as_ref())?;
                let runs = tree_runs.borrow();
                let failing_neg = select_failing_negative_run(&plan, negative_tree, &runs);
                verify_negative_run(v, failing_neg, head_run)?;
            }
            println!("fail");
        }
        removal::Outcome::Unsure(_) => unreachable!("handled above"),
    }
    Ok(())
}

fn select_failing_negative_run<'a>(
    plan: &ci::Plan,
    negative_tree: &str,
    runs: &'a BTreeMap<String, (bool, Option<LibtestRun>)>,
) -> Option<&'a LibtestRun> {
    if let Some(j) = &plan.judging {
        for trial in &j.restored {
            if let Some((false, Some(parsed))) = runs.get(&trial.tree) {
                return Some(parsed);
            }
        }
    }
    runs.get(negative_tree).and_then(|(_, p)| p.as_ref())
}

fn verify_head_run<'a>(
    v: &cargo_inspect::CargoVerification,
    head_run: Option<&'a LibtestRun>,
) -> Result<&'a LibtestRun> {
    let run = head_run.ok_or("missing libtest output from head execution")?;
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
    if !v.head_has_harness_false {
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

    let mut neg_executed: BTreeMap<&str, usize> = BTreeMap::new();
    for (k, &c) in &run.passed {
        *neg_executed.entry(k.as_str()).or_insert(0) += c;
    }
    for (k, &c) in &run.failed {
        *neg_executed.entry(k.as_str()).or_insert(0) += c;
    }
    let unrun: Vec<String> = v
        .added_active_tests
        .iter()
        .filter(|(k, needed)| neg_executed.get(k.as_str()).copied().unwrap_or(0) < **needed)
        .take(5)
        .map(|(k, _)| k.clone())
        .collect();
    if !unrun.is_empty() {
        return Err(format!(
            "newly added test(s) did not execute during the negative run ([{}]); run `cargo test` with `--no-fail-fast` so every new test target executes",
            unrun.join(", ")
        )
        .into());
    }
    Ok(())
}

fn sanitized_command(program: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.env_remove("GITHUB_OUTPUT")
        .env_remove("GITHUB_ENV")
        .env_remove("GITHUB_PATH")
        .env_remove("GITHUB_STEP_SUMMARY");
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

fn parse_libtest_run_output(stdout: &str, stderr: &str) -> LibtestRun {
    let mut out = LibtestRun::default();
    let parse_stream = |stream: &str, out: &mut LibtestRun| {
        for line in stream.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed
                .strip_prefix("test result: ok.")
                .or_else(|| trimmed.strip_prefix("test result: FAILED."))
            {
                out.summary_saw_any = true;
                for part in rest.split(';') {
                    let mut words = part.split_whitespace();
                    if let (Some(n), Some(kind)) = (
                        words.next().and_then(|s| s.parse::<usize>().ok()),
                        words.next(),
                    ) {
                        match kind {
                            "passed" => out.summary_passed = out.summary_passed.saturating_add(n),
                            "failed" => out.summary_failed = out.summary_failed.saturating_add(n),
                            _ => {}
                        }
                    }
                }
                continue;
            }
            let Some(rest) = trimmed.strip_prefix("test ") else {
                continue;
            };
            let Some((raw_name, status)) = rest.rsplit_once(" ... ") else {
                continue;
            };
            let status = status.trim();
            // Strip optional ` - should panic` suffix printed by libtest on
            // `#[should_panic]` tests (`test foo - should panic ... ok`).
            let raw_name = raw_name
                .strip_suffix(" - should panic")
                .unwrap_or(raw_name)
                .trim();
            let norm_name = normalize_libtest_name(raw_name);
            if status == "ok" {
                *out.passed.entry(norm_name).or_insert(0) += 1;
            } else if status == "FAILED" {
                *out.failed.entry(norm_name).or_insert(0) += 1;
            }
        }
    };
    parse_stream(stdout, &mut out);
    if !out.summary_saw_any && out.passed.is_empty() && out.failed.is_empty() {
        parse_stream(stderr, &mut out);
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
