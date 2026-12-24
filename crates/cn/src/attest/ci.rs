//! Trusted CI orchestration. Git supplies object identities; `prepare-negative`
//! and `attest ci` never execute candidate code. `judge-negative` runs in the
//! unprivileged test job with mandatory old-code (`base_tree`) and positive
//! (`head_tree`) controls plus compiler-backed Cargo/Rust inspection.
use std::path::PathBuf;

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

/// Run the negative command with mandatory old-code (`base_tree`) and positive
/// (`head_tree`) controls plus compiler-backed Cargo/Rust inspection when
/// applicable. Prints `none`, `pass`, or `fail`; any violation or ambiguous
/// failure exits nonzero and prints nothing to stdout.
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
    let run_tree = |tree: &str| -> Result<(bool, Option<usize>)> {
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
        let (status, executed_count) = if capture_output {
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
            let count =
                sum_libtest_summary_counts(&stdout).or_else(|| sum_libtest_summary_counts(&stderr));
            (output.status, count)
        } else {
            let status = sanitized_command(&args.run)
                .arg(tree)
                .stdout(std::io::stderr())
                .status()?;
            (status, None)
        };
        match status.code() {
            Some(0) => Ok((true, executed_count)),
            Some(code) if fail_codes.contains(&code) => Ok((false, executed_count)),
            _ => Err(format!("the negative command's run broke on tree {tree}: {status}").into()),
        }
    };

    let verification = if use_cargo {
        let repo = args
            .repo
            .as_deref()
            .ok_or("--repo is required for Cargo verification")?;
        Some(cargo_inspect::verify_plan(repo, &plan)?)
    } else {
        None
    };

    let Some(negative_tree) = &plan.tree else {
        if let Some(v) = &verification
            && !plan.non_test_paths.is_empty()
        {
            let (head_passed, head_executed) = run_tree(&plan.head_tree)?;
            if !head_passed {
                return Err(format!(
                    "the negative command failed on the candidate head tree {}; cannot attest `none` when head does not pass",
                    plan.head_tree
                )
                .into());
            }
            verify_head_executed_count(v, head_executed)?;
        }
        println!("none");
        return Ok(());
    };

    let outcome = removal::judge(
        &plan.base_tree,
        negative_tree,
        plan.judging.as_ref(),
        |tree| Ok(run_tree(tree)?.0),
    )?;
    match outcome {
        removal::Outcome::Pass => println!("pass"),
        removal::Outcome::Fail => {
            let (head_passed, head_executed) = run_tree(&plan.head_tree)?;
            if !head_passed {
                return Err(format!(
                    "the negative command failed on the candidate head tree {}; a runner that does not pass on head cannot prove a negative failure",
                    plan.head_tree
                )
                .into());
            }
            if let Some(v) = &verification {
                verify_head_executed_count(v, head_executed)?;
            }
            println!("fail");
        }
        removal::Outcome::Unsure(why) => return Err(format!("can't tell: {why}").into()),
    }
    Ok(())
}

fn sanitized_command(program: &std::path::Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.env_remove("GITHUB_OUTPUT")
        .env_remove("GITHUB_ENV")
        .env_remove("GITHUB_PATH")
        .env_remove("GITHUB_STEP_SUMMARY");
    cmd
}

fn verify_head_executed_count(
    v: &cargo_inspect::CargoVerification,
    head_executed: Option<usize>,
) -> Result<()> {
    let listed = v.head_harness_test_count + v.head_doctest_count;
    if let Some(executed) = head_executed {
        if executed > listed {
            return Err(format!(
                "head executed {executed} libtest test(s), exceeding the {listed} test(s) reported by `--list`; refusing to trust test listing"
            )
            .into());
        }
        if listed > 0 && !v.head_has_harness_false && executed == 0 {
            return Err(format!(
                "head reported 0 executed tests even though `--list` found {listed} test(s); refusing to trust a skipped runner"
            )
            .into());
        }
    }
    Ok(())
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

/// Sum `(passed + failed + ignored)` across all libtest/rustdoc `test result: ok.`
/// summary lines, returning `None` if no libtest summary lines were emitted.
fn sum_libtest_summary_counts(clean: &str) -> Option<usize> {
    let mut saw_any = false;
    let mut total = 0usize;
    for line in clean.lines() {
        let Some(rest) = line.trim().strip_prefix("test result: ok.") else {
            continue;
        };
        saw_any = true;
        for part in rest.split(';') {
            let mut words = part.split_whitespace();
            if let (Some(n), Some(kind)) = (
                words.next().and_then(|s| s.parse::<usize>().ok()),
                words.next(),
            ) && matches!(kind, "passed" | "failed" | "ignored")
            {
                total = total.saturating_add(n);
            }
        }
    }
    saw_any.then_some(total)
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
