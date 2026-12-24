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

mod libtest;
mod verify_run;
mod wrap;

use self::libtest::{output_has_compile_or_runner_failure, output_has_test_failure, strip_ansi};
use self::verify_run::{TreeExecution, verify_negative_run, verify_tree_pass_run};
pub(crate) use self::wrap::maybe_run_wrapper;
use self::wrap::{IpcRecorder, RecordedBinary, RecordedRun};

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
    /// (`cargo build`, `cargo test --no-run -v`, `--emit=mir`, `--list`, and
    /// unified `--workspace --doc -- --list` across `base_tree`, deletion
    /// controls, `negative`, and `head_tree`).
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

    let cargo_repo = if use_cargo {
        Some(
            args.repo
                .as_deref()
                .ok_or("--repo is required for Cargo verification")?,
        )
    } else {
        None
    };

    let recorder = if use_cargo {
        Some(IpcRecorder::new(&args.cargo_args)?)
    } else {
        None
    };

    let earlier_bins_by_hash: RefCell<BTreeMap<String, RecordedBinary>> =
        RefCell::new(BTreeMap::new());
    let capture_output = fail_codes.contains(&101) || use_cargo;

    let run_tree = |tree: &str| -> Result<TreeExecution> {
        let configured_runners = match (cargo_repo, &recorder) {
            (Some(repo), Some(rec)) => {
                let triples: Vec<String> = rec
                    .runner_shims()
                    .iter()
                    .map(|(t, _, _)| t.clone())
                    .collect();
                cargo_inspect::resolve_configured_runners(repo, tree, &triples)?
            }
            _ => BTreeMap::new(),
        };

        if let Some(rec) = &recorder {
            rec.begin_tree(tree);
        }

        if let Some(build) = &args.build {
            eprintln!("building tree {tree}");
            let bstatus =
                sanitized_command(build, recorder.as_ref(), tree, false, &configured_runners)
                    .arg(tree)
                    .stdout(std::io::stderr())
                    .status()?;
            if !bstatus.success() {
                if let Some(rec) = &recorder {
                    let _ = rec.finish_tree(tree);
                }
                return Err(
                    format!("the negative build command failed on tree {tree}: {bstatus}").into(),
                );
            }
        }
        eprintln!("running the negative command on tree {tree}");
        // Its output is never this command's, which is the verdict word.
        let (status, stdout, stderr) = if capture_output {
            let output = sanitized_command(
                &args.run,
                recorder.as_ref(),
                tree,
                true,
                &configured_runners,
            )
            .arg(tree)
            .output()?;
            use std::io::Write as _;
            let _ = std::io::stderr().write_all(&output.stdout);
            let _ = std::io::stderr().write_all(&output.stderr);
            (
                output.status,
                strip_ansi(&output.stdout),
                strip_ansi(&output.stderr),
            )
        } else {
            let status = sanitized_command(
                &args.run,
                recorder.as_ref(),
                tree,
                false,
                &configured_runners,
            )
            .arg(tree)
            .stdout(std::io::stderr())
            .status()?;
            (status, String::new(), String::new())
        };

        let recorded = recorder
            .as_ref()
            .map(|r| r.finish_tree(tree))
            .unwrap_or_default();

        if fail_codes.contains(&101) && status.code() == Some(101) {
            if output_has_compile_or_runner_failure(&stdout)
                || output_has_compile_or_runner_failure(&stderr)
            {
                return Err(format!(
                    "the negative command failed to compile or execute tests on tree {tree} rather than failing at test runtime"
                )
                .into());
            }
            let has_recorded_test_fail = recorded.runs.iter().any(|r| match r {
                RecordedRun::Test { exit_code, .. } | RecordedRun::Doc { exit_code, .. } => {
                    *exit_code != 0
                }
            });
            let ok_for_101 = output_has_test_failure(&stdout)
                || output_has_test_failure(&stderr)
                || (use_cargo && has_recorded_test_fail);
            if !ok_for_101 {
                return Err(format!(
                    "the negative command exited 101 on tree {tree} without reporting any executed test failure (`test result: FAILED.` or recorded failing test binary)"
                )
                .into());
            }
        }

        for b in &recorded.bins {
            if !b.exe_hash.is_empty() {
                earlier_bins_by_hash
                    .borrow_mut()
                    .insert(b.exe_hash.clone(), b.clone());
            }
        }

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
            compile_configs: recorded.compile_configs,
            bins: recorded.bins,
            runs: recorded.runs,
        })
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
                let earlier = earlier_bins_by_hash.borrow();
                verify_tree_pass_run(
                    "head",
                    &v.head_targets,
                    &v.head_doctests,
                    &v.head_compile_configs,
                    &v.head_prod_hashes,
                    &head_exec,
                    &earlier,
                )?;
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
                let earlier = earlier_bins_by_hash.borrow();
                let base_exec = runs
                    .get(&plan.base_tree)
                    .ok_or("missing execution record for the unmodified base tree")?;
                verify_tree_pass_run(
                    "base",
                    &v.base_targets,
                    &v.base_doctests,
                    &v.base_compile_configs,
                    &v.base_prod_hashes,
                    base_exec,
                    &earlier,
                )?;

                // Verify full coverage on EVERY old-code deletion control tree
                // (`removed` and `restored[*].control`) whose passing result
                // authorized failure attribution.
                if let (Some(repo), Some(judging)) = (cargo_repo, &plan.judging) {
                    let mut control_trees: Vec<(&str, &str)> =
                        vec![("removed-control", &judging.removed)];
                    for r in &judging.restored {
                        control_trees.push(("restored-control", &r.control));
                    }
                    for (ctrl_label, ctrl_tree) in control_trees {
                        if let Some(ctrl_exec) = runs.get(ctrl_tree)
                            && ctrl_exec.passed
                        {
                            let ctrl_snap = cargo_inspect::inspect_tree_with_args(
                                repo,
                                ctrl_tree,
                                &args.cargo_args,
                            )?;
                            verify_tree_pass_run(
                                ctrl_label,
                                &ctrl_snap.target_expectations(),
                                &ctrl_snap.doctest_expectations(),
                                ctrl_snap.test_compile_configs(),
                                ctrl_snap.compiled_file_hashes(),
                                ctrl_exec,
                                &earlier,
                            )?;
                        }
                    }
                }

                let head_pass = verify_tree_pass_run(
                    "head",
                    &v.head_targets,
                    &v.head_doctests,
                    &v.head_compile_configs,
                    &v.head_prod_hashes,
                    &head_exec,
                    &earlier,
                )?;
                let neg_exec = runs
                    .get(negative_tree)
                    .ok_or("missing execution record for the signed negative tree")?;
                // Always verify target-qualified coverage, blob binding, and
                // failure attribution on the exact signed `negative_tree`.
                verify_negative_run(v, neg_exec, &head_pass, &earlier)?;
            }
            println!("fail");
        }
        removal::Outcome::Unsure(_) => unreachable!("handled above"),
    }
    Ok(())
}

fn sanitized_command(
    program: &Path,
    recorder: Option<&IpcRecorder>,
    tree: &str,
    wrap_runners: bool,
    configured_runners: &BTreeMap<String, Vec<String>>,
) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.env_remove("GITHUB_OUTPUT")
        .env_remove("GITHUB_ENV")
        .env_remove("GITHUB_PATH")
        .env_remove("GITHUB_STEP_SUMMARY");
    if let Some(rec) = recorder {
        match std::env::var("RUSTC_WORKSPACE_WRAPPER") {
            Ok(prev) if !prev.is_empty() => {
                cmd.env("CONARY_PREV_WORKSPACE_WRAPPER", prev);
            }
            _ => {
                cmd.env_remove("CONARY_PREV_WORKSPACE_WRAPPER");
            }
        }
        cmd.env("RUSTC_WORKSPACE_WRAPPER", rec.rustc_shim());
        cmd.env("CONARY_IPC_SOCK", rec.sock_path());
        cmd.env("CONARY_IPC_TOKEN", rec.token());
        cmd.env("CONARY_IPC_TREE", tree);

        if wrap_runners {
            let mut prev_runners: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (triple, var, shim) in rec.runner_shims() {
                if let Ok(prev) = std::env::var(var)
                    && !prev.is_empty()
                {
                    let argv: Vec<String> = prev.split_whitespace().map(str::to_owned).collect();
                    if !argv.is_empty() {
                        prev_runners.insert(triple.clone(), argv);
                    }
                } else if let Some(cfg_argv) = configured_runners.get(triple) {
                    prev_runners.insert(triple.clone(), cfg_argv.clone());
                }
                cmd.env(var, shim);
            }
            if !prev_runners.is_empty() {
                if let Ok(json) = serde_json::to_string(&prev_runners) {
                    cmd.env("CONARY_PREV_TEST_RUNNER_JSON", json);
                }
            } else {
                cmd.env_remove("CONARY_PREV_TEST_RUNNER_JSON");
            }
            match std::env::var("RUSTDOC") {
                Ok(prev) if !prev.is_empty() => {
                    cmd.env("CONARY_PREV_RUSTDOC", prev);
                }
                _ => {
                    cmd.env_remove("CONARY_PREV_RUSTDOC");
                }
            }
            cmd.env("RUSTDOC", rec.rustdoc_shim());
        } else {
            cmd.env_remove("CONARY_PREV_TEST_RUNNER_JSON");
        }
    }
    cmd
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
