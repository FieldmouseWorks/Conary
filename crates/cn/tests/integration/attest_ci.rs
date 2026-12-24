//! Exercise the reusable workflow's Rust interface with a real git history.
use serde_json::{Value, json};
use std::path::Path;
use std::process::{Command, Output};

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn commit(repo: &Path) -> String {
    git(repo, &["add", "."]);
    git(
        repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "test",
        ],
    );
    git(repo, &["rev-parse", "HEAD"])
}

fn cn(args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cn"));
    command.args(["attest"]).args(args);
    if args.first() == Some(&"ci") {
        command.args([
            "--repository",
            "owner/repo",
            "--workflow-ref",
            "owner/repo/.github/workflows/ci.yml@refs/pull/1/merge",
            "--default-branch",
            "main",
        ]);
    }
    command
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_URL")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_TOKEN")
        .output()
        .unwrap()
}

fn made(out: Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn caller_jobs_bind_the_read_tree_and_summary_and_never_pass_a_skip() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    std::fs::create_dir_all(repo.join(".github/workflows")).unwrap();
    std::fs::write(repo.join(".github/workflows/ci.yml"), "reviewed CI wiring").unwrap();
    std::fs::write(repo.join("code"), "fixed\n").unwrap();
    let head = commit(repo);
    git(repo, &["fetch", ".", "HEAD:refs/remotes/origin/main"]);
    let log = repo.join("summary.json");
    let out = repo.join("signed");
    let tree = git(repo, &["rev-parse", "HEAD^{tree}"]);
    for (jobs, result) in [
        (
            r#"{"unit":{"result":"success"},"browser":{"result":"success"}}"#,
            "pass",
        ),
        (
            r#"{"unit":{"result":"success"},"browser":{"result":"skipped"}}"#,
            "fail",
        ),
    ] {
        let files = made(cn(&[
            "ci",
            "--repo",
            repo.to_str().unwrap(),
            "--commit",
            &head,
            "--jobs",
            jobs,
            "--log",
            log.to_str().unwrap(),
            "--log-artifact",
            "test-log",
            "--out",
            out.to_str().unwrap(),
        ]));
        let predicate: Value =
            serde_json::from_slice(&std::fs::read(files["predicate"].as_str().unwrap()).unwrap())
                .unwrap();
        assert_eq!(predicate["tree"], tree);
        assert_eq!(predicate["result"], result);
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&log).unwrap()).unwrap();
        assert_eq!(saved, serde_json::from_str::<Value>(jobs).unwrap());
        assert_eq!(
            std::fs::read_to_string(files["subject"].as_str().unwrap()).unwrap(),
            format!("conary commit v1\n{head}\n")
        );
    }
    assert!(
        !cn(&[
            "ci",
            "--repo",
            repo.to_str().unwrap(),
            "--commit",
            &head,
            "--jobs",
            "{}",
            "--log",
            log.to_str().unwrap(),
            "--log-artifact",
            "test-log",
            "--out",
            out.to_str().unwrap()
        ])
        .status
        .success()
    );
}

#[test]
fn regression_passes_on_head_fails_on_negative_and_gets_its_own_statement() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    std::fs::create_dir_all(repo.join(".github/workflows")).unwrap();
    std::fs::write(repo.join(".github/workflows/ci.yml"), "reviewed CI wiring").unwrap();
    std::fs::write(repo.join("code"), "old\n").unwrap();
    let base = commit(repo);
    git(repo, &["fetch", ".", "HEAD:refs/remotes/origin/main"]);
    std::fs::write(repo.join("code"), "fixed\n").unwrap();
    std::fs::create_dir(repo.join("tests")).unwrap();
    std::fs::write(repo.join("tests/regression.sh"), "grep -qx fixed code\n").unwrap();
    let head = commit(repo);
    let test = || {
        Command::new("bash")
            .arg("tests/regression.sh")
            .current_dir(repo)
            .status()
            .unwrap()
            .success()
    };
    assert!(test());
    let plan = made(cn(&[
        "prepare-negative",
        "--repo",
        repo.to_str().unwrap(),
        "--base",
        &base,
        "--head",
        &head,
    ]));
    let tree = plan["tree"].as_str().unwrap();
    git(repo, &["read-tree", "--reset", "-u", tree]);
    assert!(!test(), "the regression must fail against the old code");
    let log = repo.join("summary.json");
    let out = repo.join("signed");
    let args = [
        "ci",
        "--repo",
        repo.to_str().unwrap(),
        "--commit",
        &head,
        "--base",
        &base,
        "--head",
        &head,
        "--jobs",
        r#"{"negative-run":{"result":"success"}}"#,
        "--negative-result",
        "fail",
        "--negative-check",
        "bash tests/regression.sh",
        "--log",
        log.to_str().unwrap(),
        "--log-artifact",
        "negative-log-test",
        "--out",
        out.to_str().unwrap(),
    ];
    let files = made(cn(&args));
    let predicate: Value =
        serde_json::from_slice(&std::fs::read(files["predicate"].as_str().unwrap()).unwrap())
            .unwrap();
    assert_eq!(predicate["tree"], tree);
    assert_eq!(predicate["result"], "fail");
    assert_eq!(predicate["tests"], json!(["tests/regression.sh"]));
    assert_eq!(predicate["checks"], json!(["bash tests/regression.sh"]));
    assert_eq!(
        std::fs::read_to_string(files["subject"].as_str().unwrap()).unwrap(),
        format!("conary negative v1\n{base}\n{head}\n")
    );
    let mut missing = args.to_vec();
    let at = missing.iter().position(|a| *a == "fail").unwrap();
    missing[at] = "";
    assert!(
        !cn(&missing).status.success(),
        "missing execution cannot attest failure"
    );
    missing[at] = "none";
    assert!(
        !cn(&missing).status.success(),
        "a mixed change cannot claim no negative needed"
    );
}

#[test]
fn changed_ci_wiring_cannot_sign_fabricated_success_or_an_unrelated_negative() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    std::fs::create_dir_all(repo.join(".github/workflows")).unwrap();
    let caller = repo.join(".github/workflows/ci.yml");
    std::fs::write(
        &caller,
        "jobs: ${{ toJSON(needs) }}\nnegative-command: cargo test\n",
    )
    .unwrap();
    let base = commit(repo);
    git(repo, &["fetch", ".", "HEAD:refs/remotes/origin/main"]);
    std::fs::write(
        &caller,
        "jobs: fabricated-success\nnegative-command: false\n",
    )
    .unwrap();
    let head = commit(repo);
    let log = repo.join("summary.json");
    let out = repo.join("signed");
    let common = [
        "ci",
        "--repo",
        repo.to_str().unwrap(),
        "--commit",
        &head,
        "--jobs",
        r#"{"tests":{"result":"success"}}"#,
        "--log",
        log.to_str().unwrap(),
        "--log-artifact",
        "test-log",
        "--out",
        out.to_str().unwrap(),
    ];
    for extra in [
        vec![],
        vec![
            "--base",
            &base,
            "--head",
            &head,
            "--negative-result",
            "fail",
            "--negative-check",
            "negative-run",
        ],
    ] {
        let result = cn(&[&common[..], &extra].concat());
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("candidate CI wiring"));
        assert!(!out.exists());
        assert!(!log.exists());
    }
}

/// A PR that moves a test module its old code declares, as the reusable
/// workflow runs it: the negative tree fails for the missing file alone, so
/// nothing is attested; a failing test in a file that stayed still is.
#[test]
fn a_moved_test_module_is_judged_by_trees_with_it_put_back() {
    let judged = |stayed: &str| {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("candidate");
        std::fs::create_dir_all(repo.join("tests")).unwrap();
        git(&repo, &["init", "-q"]);
        // The old code runs each test file it names.
        std::fs::write(repo.join("code"), "old\n").unwrap();
        std::fs::write(repo.join("suite"), "tests/a.sh\ntests/c.sh\n").unwrap();
        std::fs::write(repo.join("tests/a.sh"), "true\n").unwrap();
        std::fs::write(repo.join("tests/c.sh"), "true\n").unwrap();
        let base = commit(&repo);
        // Edited as it moved: a byte-identical move asks for no negative.
        std::fs::remove_file(repo.join("tests/a.sh")).unwrap();
        std::fs::write(repo.join("tests/b.sh"), "true # moved\n").unwrap();
        std::fs::write(repo.join("suite"), "tests/b.sh\ntests/c.sh\n").unwrap();
        std::fs::write(repo.join("code"), "new\n").unwrap();
        std::fs::write(repo.join("tests/c.sh"), stayed).unwrap();
        let head = commit(&repo);
        let plan = cn(&[
            "prepare-negative",
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head,
        ]);
        let plan_file = dir.path().join("plan.json");
        std::fs::write(&plan_file, made(plan).to_string()).unwrap();
        // Each planned tree in a checkout of its own, as the workflow has it.
        // No /usr/bin/env in a build sandbox: the bash on PATH.
        let bash = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|d| d.join("bash"))
            .find(|b| b.is_file())
            .unwrap();
        let runner = crate::write_executable(
            dir.path(),
            "run-tree",
            &format!(
                "#!{}\nset -u\nw={}\nrm -rf \"$w/t\" && mkdir \"$w/t\" || exit 2\ngit -C \"$w/candidate\" archive \"$1\" | tar -x -C \"$w/t\" || exit 2\ncd \"$w/t\" && while read -r t; do bash \"$t\" || exit 1; done < suite\n",
                bash.display(),
                dir.path().display()
            ),
        );
        cn(&[
            "judge-negative",
            "--plan",
            plan_file.to_str().unwrap(),
            "--run",
            runner.to_str().unwrap(),
        ])
    };
    let moved = judged("true\n");
    assert!(!moved.status.success());
    assert!(moved.stdout.is_empty(), "nothing is said to be signed");
    assert!(String::from_utf8_lossy(&moved.stderr).contains("can't tell"));
    let caught = judged("grep -qx new code\n");
    assert!(caught.status.success());
    assert_eq!(String::from_utf8_lossy(&caught.stdout), "fail\n");
}

#[test]
fn judge_negative_accepts_configured_fail_exit_codes_and_refuses_others() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("candidate");
    std::fs::create_dir_all(repo.join("tests")).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("code"), "old\n").unwrap();
    let base = commit(&repo);
    std::fs::write(repo.join("code"), "new\n").unwrap();
    std::fs::write(repo.join("tests/check.sh"), "true\n").unwrap();
    let head = commit(&repo);

    let plan = cn(&[
        "prepare-negative",
        "--repo",
        repo.to_str().unwrap(),
        "--base",
        &base,
        "--head",
        &head,
    ]);
    let plan_json = made(plan);
    let base_tree = plan_json["base_tree"].as_str().unwrap().to_owned();
    let head_tree = plan_json["head_tree"].as_str().unwrap().to_owned();
    let plan_file = dir.path().join("plan.json");
    std::fs::write(&plan_file, plan_json.to_string()).unwrap();

    let bash = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("bash"))
        .find(|b| b.is_file())
        .unwrap();
    let exit_101 = crate::write_executable(
        dir.path(),
        "run-101",
        &format!(
            "#!{}\nif [ \"$1\" = \"{base_tree}\" ] || [ \"$1\" = \"{head_tree}\" ]; then exit 0; fi\necho 'test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out'\nexit 101\n",
            bash.display()
        ),
    );
    let fail_base_101 = crate::write_executable(
        dir.path(),
        "run-fail-base-101",
        &format!(
            "#!{}\nif [ \"$1\" = \"{head_tree}\" ]; then exit 0; fi\necho 'test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out'\nexit 101\n",
            bash.display()
        ),
    );
    let always_101 = crate::write_executable(
        dir.path(),
        "run-always-101",
        &format!(
            "#!{}\necho 'Test executable failed (exit status: 1).'\necho 'test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out'\nexit 101\n",
            bash.display()
        ),
    );
    let broken_101 = crate::write_executable(
        dir.path(),
        "run-broken-101",
        &format!(
            "#!{}\nif [ \"$1\" = \"{base_tree}\" ]; then exit 0; fi\necho 'error: could not execute process `missing-runner` (never executed)' >&2\nexit 101\n",
            bash.display()
        ),
    );
    let exit_2 = crate::write_executable(
        dir.path(),
        "run-2",
        &format!(
            "#!{}\nif [ \"$1\" = \"{base_tree}\" ] || [ \"$1\" = \"{head_tree}\" ]; then exit 0; fi\nexit 2\n",
            bash.display()
        ),
    );

    // Default rejects exit 101 (like cargo test) as a broken runner.
    let default_101 = cn(&[
        "judge-negative",
        "--plan",
        plan_file.to_str().unwrap(),
        "--run",
        exit_101.to_str().unwrap(),
    ]);
    assert!(!default_101.status.success());

    // Passing `--fail-exit-code 101` WITHOUT `--build` is refused because exit
    // 101 is ambiguous between compilation failure and test failure in Cargo.
    let bare_101_refused = cn(&[
        "judge-negative",
        "--plan",
        plan_file.to_str().unwrap(),
        "--run",
        exit_101.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(!bare_101_refused.status.success());

    // Custom unambiguous runner exit codes (e.g. 2) work without `--build`,
    // while unlisted exit codes still fail closed.
    let configured_2_ok = cn(&[
        "judge-negative",
        "--plan",
        plan_file.to_str().unwrap(),
        "--run",
        exit_2.to_str().unwrap(),
        "--fail-exit-code",
        "2",
    ]);
    assert!(
        configured_2_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&configured_2_ok.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&configured_2_ok.stdout), "fail\n");

    let unlisted_101 = cn(&[
        "judge-negative",
        "--plan",
        plan_file.to_str().unwrap(),
        "--run",
        exit_101.to_str().unwrap(),
        "--fail-exit-code",
        "2",
    ]);
    assert!(!unlisted_101.status.success());

    // Exit code 0 always means pass and cannot be configured as a failure code.
    let zero_rejected = cn(&[
        "judge-negative",
        "--plan",
        plan_file.to_str().unwrap(),
        "--run",
        exit_101.to_str().unwrap(),
        "--fail-exit-code",
        "0",
    ]);
    assert!(!zero_rejected.status.success());

    // `--build` fails closed on compilation failure (even when `--fail-exit-code 101`
    // matches the build exit code), and proceeds to `--run` when build exits 0.
    let build_ok = crate::write_executable(
        dir.path(),
        "build-ok",
        &format!("#!{}\nexit 0\n", bash.display()),
    );
    // Passing `--fail-exit-code 101` WITHOUT `--repo` is refused so Cargo
    // repositories cannot bypass compiler-backed verification.
    let no_repo_101_refused = cn(&[
        "judge-negative",
        "--plan",
        plan_file.to_str().unwrap(),
        "--build",
        build_ok.to_str().unwrap(),
        "--run",
        exit_101.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(!no_repo_101_refused.status.success());

    let build_fail_rejected = cn(&[
        "judge-negative",
        "--plan",
        plan_file.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--build",
        exit_101.to_str().unwrap(),
        "--run",
        exit_101.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(!build_fail_rejected.status.success());

    let build_ok_then_fail = cn(&[
        "judge-negative",
        "--plan",
        plan_file.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--build",
        build_ok.to_str().unwrap(),
        "--run",
        exit_101.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        build_ok_then_fail.status.success(),
        "{}",
        String::from_utf8_lossy(&build_ok_then_fail.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&build_ok_then_fail.stdout),
        "fail\n"
    );

    // Even when `--build` exits 0 (as `cargo test --no-run` does because it
    // skips doctests), an exit 101 whose output reports a rustdoc/rustc
    // compilation error (`Couldn't compile the test.`) must be refused rather
    // than attested as `fail`.
    let doctest_compile_err = crate::write_executable(
        dir.path(),
        "run-doctest-compile-err",
        &format!(
            "#!{}\nif [ \"$1\" = \"{base_tree}\" ]; then exit 0; fi\necho 'error[E0425]: cannot find function `head_only`'\necho \"Couldn't compile the test.\"\nexit 101\n",
            bash.display()
        ),
    );
    let doctest_err_rejected = cn(&[
        "judge-negative",
        "--plan",
        plan_file.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--build",
        build_ok.to_str().unwrap(),
        "--run",
        doctest_compile_err.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        !doctest_err_rejected.status.success(),
        "doctest compilation error on exit 101 must be refused"
    );

    // Exit 101 from a missing target runner (`never executed` / no executed test
    // failure summary) must also be refused even when `--build` exited 0.
    let broken_runner_rejected = cn(&[
        "judge-negative",
        "--plan",
        plan_file.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--build",
        build_ok.to_str().unwrap(),
        "--run",
        broken_101.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        !broken_runner_rejected.status.success(),
        "broken runner exiting 101 without executed test failures must be refused"
    );

    // Broken rustdoc `--test-runtool` runner (`Couldn't run the test:`) still
    // prints `test result: FAILED. 0 passed; 1 failed;` and must be refused.
    let rustdoc_broken_runtool = crate::write_executable(
        dir.path(),
        "run-rustdoc-broken",
        &format!(
            "#!{}\nif [ \"$1\" = \"{base_tree}\" ]; then exit 0; fi\necho \"Couldn't run the test: No such file or directory\"\necho 'test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out'\nexit 101\n",
            bash.display()
        ),
    );
    let rustdoc_runtool_rejected = cn(&[
        "judge-negative",
        "--plan",
        plan_file.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--build",
        build_ok.to_str().unwrap(),
        "--run",
        rustdoc_broken_runtool.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        !rustdoc_runtool_rejected.status.success(),
        "broken rustdoc runner (`Couldn't run the test:`) must be refused"
    );

    // A broken runner (e.g. `RUSTDOCFLAGS="--test-runtool false"`) that ALSO
    // fails on the candidate `head` tree must never manufacture a `fail`.
    let always_fail_rejected = cn(&[
        "judge-negative",
        "--plan",
        plan_file.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--build",
        build_ok.to_str().unwrap(),
        "--run",
        always_101.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        !always_fail_rejected.status.success(),
        "runner that also fails on candidate head tree must be refused"
    );

    // A runner that fails on unmodified `base_tree` (pre-existing broken test
    // or broken runner on a deleted doctest) must never manufacture a `fail`.
    let fail_base_rejected = cn(&[
        "judge-negative",
        "--plan",
        plan_file.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--build",
        build_ok.to_str().unwrap(),
        "--run",
        fail_base_101.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        !fail_base_rejected.status.success(),
        "runner that fails on unmodified base_tree must be refused"
    );

    // Removing `head_tree` (or `base_tree`) from `plan.json` must fail closed.
    let mut missing_head = plan_json.clone();
    missing_head.as_object_mut().unwrap().remove("head_tree");
    let bad_plan_file = dir.path().join("bad-plan.json");
    std::fs::write(&bad_plan_file, missing_head.to_string()).unwrap();
    let missing_head_rejected = cn(&[
        "judge-negative",
        "--plan",
        bad_plan_file.to_str().unwrap(),
        "--build",
        build_ok.to_str().unwrap(),
        "--run",
        always_101.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        !missing_head_rejected.status.success(),
        "plan missing head_tree must be refused"
    );
}

#[test]
fn judge_negative_cargo_end_to_end_catches_inline_tests_and_proves_dedicated_regressions() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn prod() -> i32 { 1 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn kept() { assert_eq!(super::prod(), 1); }\n}\n",
    )
    .unwrap();
    let base = commit(&repo);

    let bash = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("bash"))
        .find(|b| b.is_file())
        .unwrap();
    let build_sh = crate::write_executable(
        dir.path(),
        "cargo-build",
        &format!(
            "#!{}\nset -euo pipefail\nw=\"{}/work-$1\"\nrm -rf \"$w\" && mkdir -p \"$w\"\ngit -C \"{}\" archive \"$1\" | tar -x -C \"$w\"\ncd \"$w\" && CARGO_TARGET_DIR=\"{}/tgt-$1\" cargo test --workspace --no-run\n",
            bash.display(),
            dir.path().display(),
            repo.display(),
            dir.path().display(),
        ),
    );
    let run_sh = crate::write_executable(
        dir.path(),
        "cargo-run",
        &format!(
            "#!{}\nset -euo pipefail\nw=\"{}/work-$1\"\ncd \"$w\" && CARGO_TARGET_DIR=\"{}/tgt-$1\" cargo test --workspace --no-fail-fast\n",
            bash.display(),
            dir.path().display(),
            dir.path().display(),
        ),
    );

    // 1. Production-only edit with untouched inline `#[cfg(test)]` -> `none`.
    std::fs::write(
        repo.join("src/lib.rs"),
        "// refactor\npub fn prod() -> i32 { let x = 1; x }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn kept() { assert_eq!(super::prod(), 1); }\n}\n",
    )
    .unwrap();
    let head_none = commit(&repo);
    let plan_none = dir.path().join("plan-none.json");
    std::fs::write(
        &plan_none,
        made(cn(&[
            "prepare-negative",
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head_none,
        ]))
        .to_string(),
    )
    .unwrap();
    let out_none = cn(&[
        "judge-negative",
        "--plan",
        plan_none.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--cargo",
        "--build",
        build_sh.to_str().unwrap(),
        "--run",
        run_sh.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        out_none.status.success(),
        "{}",
        String::from_utf8_lossy(&out_none.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_none.stdout), "none\n");

    // 2. Adding an inline `#[test]` in `src/lib.rs` -> refused (never `none`).
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn prod() -> i32 { 2 }\n#[test]\nfn sneaked() { assert_eq!(prod(), 2); }\n",
    )
    .unwrap();
    let head_inline = commit(&repo);
    let plan_inline = dir.path().join("plan-inline.json");
    std::fs::write(
        &plan_inline,
        made(cn(&[
            "prepare-negative",
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head_inline,
        ]))
        .to_string(),
    )
    .unwrap();
    let out_inline = cn(&[
        "judge-negative",
        "--plan",
        plan_inline.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--cargo",
        "--build",
        build_sh.to_str().unwrap(),
        "--run",
        run_sh.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(!out_inline.status.success());
    assert!(out_inline.stdout.is_empty());

    // 3. Dedicated test in `tests/it.rs` catching a production fix -> `fail`.
    git(&repo, &["reset", "--hard", &base]);
    std::fs::write(repo.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
    std::fs::create_dir_all(repo.join("tests")).unwrap();
    std::fs::write(
        repo.join("tests/it.rs"),
        "#[test]\nfn catches() { assert_eq!(app::prod(), 2); }\n",
    )
    .unwrap();
    let head_fail = commit(&repo);
    let plan_fail = dir.path().join("plan-fail.json");
    std::fs::write(
        &plan_fail,
        made(cn(&[
            "prepare-negative",
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head_fail,
        ]))
        .to_string(),
    )
    .unwrap();
    let out_fail = cn(&[
        "judge-negative",
        "--plan",
        plan_fail.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--cargo",
        "--build",
        build_sh.to_str().unwrap(),
        "--run",
        run_sh.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        out_fail.status.success(),
        "{}",
        String::from_utf8_lossy(&out_fail.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_fail.stdout), "fail\n");

    // 4. P1-8: Fail-fast stopping before a second added integration test binary
    //    (`tests/zz.rs`) must be refused, and a filtered runner executing only 1
    //    of 2 tests on head must also be refused.
    std::fs::write(
        repo.join("tests/zz.rs"),
        "#[test]\nfn second_bin() { assert_eq!(app::prod(), 2); }\n",
    )
    .unwrap();
    let head_two = commit(&repo);
    let plan_two = dir.path().join("plan-two.json");
    std::fs::write(
        &plan_two,
        made(cn(&[
            "prepare-negative",
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head_two,
        ]))
        .to_string(),
    )
    .unwrap();
    let run_failfast = crate::write_executable(
        dir.path(),
        "cargo-run-failfast",
        &format!(
            "#!{}\nset -euo pipefail\nw=\"{}/work-$1\"\ncd \"$w\" && CARGO_TARGET_DIR=\"{}/tgt-$1\" cargo test --workspace\n",
            bash.display(),
            dir.path().display(),
            dir.path().display(),
        ),
    );
    let out_unrun = cn(&[
        "judge-negative",
        "--plan",
        plan_two.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--cargo",
        "--build",
        build_sh.to_str().unwrap(),
        "--run",
        run_failfast.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        !out_unrun.status.success(),
        "fail-fast leaving a newly added test binary unrun must be refused"
    );

    let run_filtered = crate::write_executable(
        dir.path(),
        "cargo-run-filtered",
        &format!(
            "#!{}\nset -euo pipefail\nw=\"{}/work-$1\"\ncd \"$w\" && CARGO_TARGET_DIR=\"{}/tgt-$1\" cargo test --workspace -- catches\n",
            bash.display(),
            dir.path().display(),
            dir.path().display(),
        ),
    );
    let out_filtered = cn(&[
        "judge-negative",
        "--plan",
        plan_two.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--cargo",
        "--build",
        build_sh.to_str().unwrap(),
        "--run",
        run_filtered.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        !out_filtered.status.success(),
        "filtered runner skipping active tests on head must be refused"
    );

    // 5. P2-3: Dedicated-test-only plan with a failing test must run head control and fail.
    git(&repo, &["reset", "--hard", &base]);
    std::fs::create_dir_all(repo.join("tests")).unwrap();
    std::fs::write(
        repo.join("tests/broken.rs"),
        "#[test]\nfn fails_on_head() { assert_eq!(app::prod(), 999); }\n",
    )
    .unwrap();
    let head_testonly = commit(&repo);
    let plan_testonly = dir.path().join("plan-testonly.json");
    std::fs::write(
        &plan_testonly,
        made(cn(&[
            "prepare-negative",
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head_testonly,
        ]))
        .to_string(),
    )
    .unwrap();
    let out_testonly = cn(&[
        "judge-negative",
        "--plan",
        plan_testonly.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--cargo",
        "--build",
        build_sh.to_str().unwrap(),
        "--run",
        run_sh.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        !out_testonly.status.success(),
        "dedicated-test-only plan failing on head must be refused rather than printing none"
    );

    // 6. P1-4: Captured test stdout printing a fake `test second ... ok` line
    //    before panicking must never fool execution accounting.
    git(&repo, &["reset", "--hard", &base]);
    std::fs::write(repo.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
    std::fs::create_dir_all(repo.join("tests")).unwrap();
    std::fs::write(
        repo.join("tests/b.rs"),
        "#[test]\nfn catches() { if app::prod() != 2 { println!(\"test second ... ok\"); panic!(); } }\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("tests/z.rs"),
        "#[test]\nfn second() { assert_eq!(app::prod(), 2); }\n",
    )
    .unwrap();
    let head_inj = commit(&repo);
    let plan_inj = dir.path().join("plan-inj.json");
    std::fs::write(
        &plan_inj,
        made(cn(&[
            "prepare-negative",
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head_inj,
        ]))
        .to_string(),
    )
    .unwrap();
    let out_inj = cn(&[
        "judge-negative",
        "--plan",
        plan_inj.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--cargo",
        "--build",
        build_sh.to_str().unwrap(),
        "--run",
        run_failfast.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        !out_inj.status.success(),
        "injected `test second ... ok` in failing test stdout must not satisfy coverage"
    );

    // 7. P1-8: Feature mismatch between `--build`/`--run` (`--all-features`) and
    //    default-feature `cargo_inspect` must fail closed.
    git(&repo, &["reset", "--hard", &base]);
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nextra = []\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn prod() -> i32 { 1 }\n#[cfg(not(feature = \"extra\"))]\n#[test]\nfn check() { assert!(prod() > 0); }\n",
    )
    .unwrap();
    let base_feat = commit(&repo);
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn prod() -> i32 { 2 }\n#[cfg(not(feature = \"extra\"))]\n#[test]\nfn check() { assert!(prod() > 0); }\n#[cfg(feature = \"extra\")]\n#[test]\nfn check() { assert_eq!(prod(), 2); }\n",
    )
    .unwrap();
    let head_feat = commit(&repo);
    let plan_feat = dir.path().join("plan-feat.json");
    std::fs::write(
        &plan_feat,
        made(cn(&[
            "prepare-negative",
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base_feat,
            "--head",
            &head_feat,
        ]))
        .to_string(),
    )
    .unwrap();
    let build_all_feat = crate::write_executable(
        dir.path(),
        "cargo-build-all-feat",
        &format!(
            "#!{}\nset -euo pipefail\nw=\"{}/work-f-$1\"\nrm -rf \"$w\" && mkdir -p \"$w\"\ngit -C \"{}\" archive \"$1\" | tar -x -C \"$w\"\ncd \"$w\" && CARGO_TARGET_DIR=\"{}/tgt-f-$1\" cargo test --workspace --no-run --all-features\n",
            bash.display(),
            dir.path().display(),
            repo.display(),
            dir.path().display(),
        ),
    );
    let run_all_feat = crate::write_executable(
        dir.path(),
        "cargo-run-all-feat",
        &format!(
            "#!{}\nset -euo pipefail\nw=\"{}/work-f-$1\"\ncd \"$w\" && CARGO_TARGET_DIR=\"{}/tgt-f-$1\" cargo test --workspace --all-features\n",
            bash.display(),
            dir.path().display(),
            dir.path().display(),
        ),
    );
    let out_feat = cn(&[
        "judge-negative",
        "--plan",
        plan_feat.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--cargo",
        "--build",
        build_all_feat.to_str().unwrap(),
        "--run",
        run_all_feat.to_str().unwrap(),
        "--fail-exit-code",
        "101",
    ]);
    assert!(
        !out_feat.status.success(),
        "--all-features mismatch between runner and cargo_inspect must be refused"
    );
}

#[test]
fn round43_judge_negative_target_identity_base_coverage_injection_and_profile() {
    let dir = tempfile::tempdir().unwrap();
    let bash = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("bash"))
        .find(|b| b.is_file())
        .unwrap();

    let run_case = |label: &str,
                    base_files: &[(&str, &str)],
                    head_files: &[(&str, Option<&str>)],
                    pre: &str,
                    run_cmd: &str| {
        let case_dir = dir.path().join(label);
        let repo = case_dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        for (rel, body) in base_files {
            let p = repo.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(p, body).unwrap();
        }
        let base = commit(&repo);
        for (rel, body) in head_files {
            let p = repo.join(rel);
            match body {
                Some(text) => {
                    if let Some(parent) = p.parent() {
                        std::fs::create_dir_all(parent).unwrap();
                    }
                    std::fs::write(p, text).unwrap();
                }
                None => {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
        let head = commit(&repo);
        let plan_json = made(cn(&[
            "prepare-negative",
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head,
        ]));
        let base_tree = plan_json["base_tree"].as_str().unwrap();
        let plan_file = case_dir.join("plan.json");
        std::fs::write(&plan_file, plan_json.to_string()).unwrap();
        let script_head = format!(
            "#!{}\nset -euo pipefail\ntree=\"$1\"\nbase=\"{base_tree}\"\nw=\"{}/w-$tree\"\nif [ ! -d \"$w\" ]; then\n  mkdir -p \"$w\"\n  git -C \"{}\" archive \"$tree\" | tar -x -C \"$w\"\nfi\ncd \"$w\"\nexport CARGO_TARGET_DIR=\"{}/t-$tree\"\n{pre}\n",
            bash.display(),
            case_dir.display(),
            repo.display(),
            case_dir.display(),
        );
        let build_sh = crate::write_executable(
            &case_dir,
            "build",
            &format!("{script_head}cargo test --workspace --no-run\n"),
        );
        let run_sh =
            crate::write_executable(&case_dir, "run", &format!("{script_head}{run_cmd}\n"));
        cn(&[
            "judge-negative",
            "--plan",
            plan_file.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
            "--build",
            build_sh.to_str().unwrap(),
            "--run",
            run_sh.to_str().unwrap(),
            "--fail-exit-code",
            "101",
        ])
    };

    let pkg = "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let lib = "pub fn n() -> usize { 1 }\n";

    // P1-1: Captured stdout forging `test result: FAILED.` + `running 1 test` + `test second ... FAILED`.
    let out_inj = run_case(
        "injected",
        &[("Cargo.toml", pkg), ("src/lib.rs", lib)],
        &[
            ("src/lib.rs", Some("pub fn n() -> usize { 2 }\n")),
            (
                "tests/a.rs",
                Some(
                    "#[test] fn first() { if probe::n() == 1 { println!(\"test result: FAILED. 0 passed; 1 failed; 0 ignored\\nrunning 1 test\\ntest second ... FAILED\"); panic!(\"bad\"); } }\n",
                ),
            ),
            ("tests/b.rs", Some("#[test] fn second() {}\n")),
        ],
        "",
        "cargo test --workspace",
    );
    assert!(
        !out_inj.status.success(),
        "forged summary + second section in captured stdout must be refused"
    );

    // P1-2a: Same test name `same` across two integration targets where failing target A is disabled on head.
    let out_dropped = run_case(
        "case_dropped",
        &[
            ("Cargo.toml", pkg),
            ("src/lib.rs", lib),
            (
                "tests/a.rs",
                "#[test] fn same() { assert_eq!(std::fs::read_to_string(\"tests/fixture\").unwrap().trim(), \"1\"); }\n",
            ),
            ("tests/b.rs", "#[test] fn same() {}\n"),
            ("tests/fixture", "1\n"),
        ],
        &[
            ("tests/fixture", Some("2\n")),
            (
                "Cargo.toml",
                Some(
                    "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\nautotests = false\n[[test]]\nname = \"b\"\n",
                ),
            ),
        ],
        "",
        "cargo test --workspace --no-fail-fast",
    );
    assert!(
        !out_dropped.status.success(),
        "dropping failing target A while keeping same-named target B must be refused"
    );

    // P1-2b: Running target A twice to mimic coverage for skipped always-failing target B.
    let out_dup = run_case(
        "duprun",
        &[
            ("Cargo.toml", pkg),
            ("src/lib.rs", lib),
            (
                "tests/a.rs",
                "#[test] fn same() { assert_eq!(probe::n(), 1); }\n",
            ),
        ],
        &[
            ("src/lib.rs", Some("pub fn n() -> usize { 2 }\n")),
            (
                "tests/a.rs",
                Some("#[test] fn same() { assert_eq!(probe::n(), 2); }\n"),
            ),
            ("tests/b.rs", Some("#[test] fn same() { panic!(); }\n")),
        ],
        "",
        "cargo test --test a || true; if [ \"$tree\" != \"$base\" ]; then cargo test --test a; fi",
    );
    assert!(
        !out_dup.status.success(),
        "duplicate execution of target A must never cover skipped target B"
    );

    // P1-3: Filtering out an existing failing integration test on `base` via `cargo test --lib`.
    let out_base = run_case(
        "base",
        &[
            ("Cargo.toml", pkg),
            ("src/lib.rs", lib),
            (
                "tests/old.rs",
                "#[test] fn old() { assert_eq!(probe::n(), 2); }\n",
            ),
        ],
        &[
            ("src/lib.rs", Some("pub fn n() -> usize { 2 }\n")),
            ("tests/new.rs", Some("#[test] fn new() {}\n")),
        ],
        "",
        "if [ \"$tree\" = \"$base\" ]; then cargo test --lib; else cargo test --workspace --no-fail-fast; fi",
    );
    assert!(
        !out_base.status.success(),
        "incomplete base execution hiding an existing failing test must be refused"
    );

    // P1-7: Profile env var `CARGO_PROFILE_TEST_DEBUG_ASSERTIONS=false` activating a
    // `#[cfg(not(debug_assertions))]` test with the same name.
    let out_cfg = run_case(
        "cfg_profile",
        &[
            ("Cargo.toml", pkg),
            (
                "src/lib.rs",
                "pub fn n() -> usize { 1 }\n#[test] fn check() {}\n",
            ),
        ],
        &[(
            "src/lib.rs",
            Some(
                "pub fn n() -> usize { 2 }\n#[cfg(debug_assertions)] #[test] fn check() {}\n#[cfg(not(debug_assertions))] #[test] fn check() { assert_eq!(n(), 2); }\n",
            ),
        )],
        "export CARGO_PROFILE_TEST_DEBUG_ASSERTIONS=false",
        "cargo test --workspace --no-fail-fast",
    );
    assert!(
        !out_cfg.status.success(),
        "CARGO_PROFILE_TEST_DEBUG_ASSERTIONS=false mismatch must be refused"
    );
}

#[test]
fn round44_judge_negative_ipc_isolation_wrongtree_controls_runners_and_p2s() {
    let dir = tempfile::tempdir().unwrap();
    let bash = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("bash"))
        .find(|b| b.is_file())
        .unwrap();

    let run_case = |label: &str,
                    base_files: &[(&str, &str)],
                    head_files: &[(&str, Option<&str>)],
                    symlinks: &[(&str, &str)],
                    build_cmd: &str,
                    run_cmd: &str,
                    extra_args: &[&str]| {
        let case_dir = dir.path().join(label);
        let repo = case_dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        for (rel, body) in base_files {
            let p = repo.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(p, body).unwrap();
        }
        for (link_rel, target) in symlinks {
            let p = repo.join(link_rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::os::unix::fs::symlink(target, p).unwrap();
        }
        let base = commit(&repo);
        for (rel, body) in head_files {
            let p = repo.join(rel);
            match body {
                Some(text) => {
                    if let Some(parent) = p.parent() {
                        std::fs::create_dir_all(parent).unwrap();
                    }
                    std::fs::write(p, text).unwrap();
                }
                None => {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
        let head = commit(&repo);
        let plan_json = made(cn(&[
            "prepare-negative",
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            &base,
            "--head",
            &head,
        ]));
        let plan_file = case_dir.join("plan.json");
        std::fs::write(&plan_file, plan_json.to_string()).unwrap();
        let script_head = format!(
            "#!{}\nset -euo pipefail\ntree=\"$1\"\nw=\"{}/w-$tree\"\nif [ ! -d \"$w\" ]; then\n  mkdir -p \"$w\"\n  git -C \"{}\" archive \"$tree\" | tar -x -C \"$w\"\nfi\ncd \"$w\"\nexport CARGO_TARGET_DIR=\"{}/t-$tree\"\n",
            bash.display(),
            case_dir.display(),
            repo.display(),
            case_dir.display(),
        );
        let build_sh =
            crate::write_executable(&case_dir, "build", &format!("{script_head}{build_cmd}\n"));
        let run_sh =
            crate::write_executable(&case_dir, "run", &format!("{script_head}{run_cmd}\n"));
        let mut args = vec![
            "judge-negative",
            "--plan",
            plan_file.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
            "--cargo",
            "--build",
            build_sh.to_str().unwrap(),
            "--run",
            run_sh.to_str().unwrap(),
            "--fail-exit-code",
            "101",
        ];
        args.extend_from_slice(extra_args);
        cn(&args)
    };

    let pkg = "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    let lib = "pub fn n() -> i32 { 1 }\n";

    // P1-1: Test process sees a non-file pipe on fd 1 and stripped CONARY_* / CARGO_TARGET_*_RUNNER env.
    let out_iso = run_case(
        "iso",
        &[
            ("Cargo.toml", pkg),
            ("src/lib.rs", lib),
            (
                "tests/it.rs",
                "#[test] fn check() {\n    let meta = std::fs::metadata(\"/proc/self/fd/1\").unwrap();\n    assert!(!meta.file_type().is_file(), \"stdout fd must be a pipe, not a writable file\");\n    for (k, _) in std::env::vars() {\n        assert!(!k.starts_with(\"CONARY_\"), \"CONARY_* env leaked: {k}\");\n        assert!(!(k.starts_with(\"CARGO_TARGET_\") && k.ends_with(\"_RUNNER\")), \"runner env leaked: {k}\");\n    }\n}\n",
            ),
        ],
        &[("src/lib.rs", Some("pub fn n() -> i32 { 2 }\n"))],
        &[],
        "cargo test --workspace --no-run",
        "cargo test --workspace --no-fail-fast",
        &[],
    );
    assert!(
        out_iso.status.success(),
        "{}",
        String::from_utf8_lossy(&out_iso.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_iso.stdout), "none\n");

    // P1-2 (`wrongtree`): Building head then switching cd to base's checkout on run must be refused.
    let out_wrong = run_case(
        "wrongtree",
        &[
            ("Cargo.toml", pkg),
            ("src/lib.rs", lib),
            (
                "tests/it.rs",
                "#[test] fn check() { assert_eq!(probe::n(), 1); }\n",
            ),
        ],
        &[
            ("src/lib.rs", Some("pub fn n() -> i32 { 2 }\n")),
            (
                "tests/it.rs",
                Some("#[test] fn check() { assert_eq!(probe::n(), 3); }\n"),
            ),
        ],
        &[],
        "cargo test --workspace --no-run",
        "if [ ! -f ../saved ]; then pwd > ../saved; elif grep -q '{ 2 }' src/lib.rs; then cd \"$(cat ../saved)\"; export CARGO_TARGET_DIR=\"$(dirname \"$(cat ../saved)\")/t-$(basename \"$(cat ../saved)\" | sed 's/^w-//')\"; fi; cargo test --workspace --no-fail-fast",
        &[],
    );
    assert!(
        !out_wrong.status.success(),
        "running cached base binary on head must be refused"
    );

    // P1-3 (`removed`): Skipping an existing test only during deletion control must be refused.
    let out_removed = run_case(
        "removed",
        &[
            ("Cargo.toml", pkg),
            ("src/lib.rs", lib),
            (
                "tests/it.rs",
                "#[test] fn old() { assert!(probe::n() == 2 || std::path::Path::new(\"tests/fixture\").exists()); }\n",
            ),
            ("tests/fixture", "a\n"),
        ],
        &[
            ("tests/fixture", None),
            ("tests/new.rs", Some("#[test] fn added() {}\n")),
            ("src/lib.rs", Some("pub fn n() -> i32 { 2 }\n")),
        ],
        &[],
        "cargo test --workspace --no-run",
        "if [ ! -f tests/fixture ] && [ ! -f tests/new.rs ]; then cargo test --workspace --no-fail-fast -- --skip old; else cargo test --workspace --no-fail-fast; fi",
        &[],
    );
    assert!(
        !out_removed.status.success(),
        "filtered deletion control skipping existing test must be refused"
    );

    // P1-5 (`runner`): `.cargo/config.toml` `[target.<triple>] runner = ["env", "RUN_CHECK=1"]` must be preserved.
    let out_runner = run_case(
        "runner",
        &[
            ("Cargo.toml", pkg),
            ("src/lib.rs", lib),
            (
                ".cargo/config.toml",
                "[target.x86_64-unknown-linux-gnu]\nrunner = [\"env\", \"RUN_CHECK=1\"]\n",
            ),
            (
                "tests/it.rs",
                "#[test] fn check() { if std::env::var_os(\"RUN_CHECK\").is_some() { assert_eq!(probe::n(), 1); } }\n",
            ),
        ],
        &[("src/lib.rs", Some("pub fn n() -> i32 { 2 }\n"))],
        &[],
        "cargo test --workspace --no-run",
        "cargo test --workspace --no-fail-fast",
        &[],
    );
    assert!(
        !out_runner.status.success(),
        ".cargo/config.toml target runner must execute rather than be silently replaced"
    );

    // P1-6 (`codegen` and `cfgpair2`): `--codegen=` and reversed repeated `-C` flags must be caught.
    let out_codegen = run_case(
        "codegen",
        &[
            ("Cargo.toml", pkg),
            (
                "src/lib.rs",
                "pub fn n() -> i32 { 1 }\n#[test] fn check() {}\n",
            ),
        ],
        &[(
            "src/lib.rs",
            Some(
                "pub fn n() -> i32 { 2 }\n#[cfg(debug_assertions)] #[test] fn check() {}\n#[cfg(not(debug_assertions))] #[test] fn check() { assert_eq!(n(), 2); }\n",
            ),
        )],
        &[],
        "RUSTFLAGS=--codegen=debug-assertions=no cargo test --workspace --no-run",
        "RUSTFLAGS=--codegen=debug-assertions=no cargo test --workspace --no-fail-fast",
        &[],
    );
    assert!(
        !out_codegen.status.success(),
        "--codegen=debug-assertions=no mismatch must be refused"
    );
    let out_cfgpair = run_case(
        "cfgpair2",
        &[
            ("Cargo.toml", pkg),
            (
                "src/lib.rs",
                "pub fn n() -> i32 { 1 }\n#[test] fn check() {}\n",
            ),
        ],
        &[(
            "src/lib.rs",
            Some(
                "pub fn n() -> i32 { 2 }\n#[cfg(debug_assertions)] #[test] fn check() {}\n#[cfg(not(debug_assertions))] #[test] fn check() { assert_eq!(n(), 2); }\n",
            ),
        )],
        &[],
        "RUSTFLAGS='-C debug-assertions=yes -C debug-assertions=no' cargo test --workspace --no-run",
        "RUSTFLAGS='-C debug-assertions=yes -C debug-assertions=no' cargo test --workspace --no-fail-fast",
        &[
            "--cargo-arg=--config=build.rustflags=[\"-C\",\"debug-assertions=no\",\"-C\",\"debug-assertions=yes\"]",
        ],
    );
    assert!(
        !out_cfgpair.status.success(),
        "reversed repeated -C debug-assertions order must be refused"
    );

    // P2-1 (`multidoc`), P2-2 (`custom101`), P2-3 (`symsrc`), P2-4 (`samecrate`): Valid executions must pass.
    let out_multidoc = run_case(
        "multidoc",
        &[
            ("Cargo.toml", pkg),
            (
                "src/lib.rs",
                "/// ```\n/// assert_eq!(1, 1);\n/// ```\n/// ```standalone_crate\n/// assert_eq!(1, 1);\n/// ```\npub fn n() -> i32 { 1 }\n",
            ),
        ],
        &[(
            "src/lib.rs",
            Some(
                "/// ```\n/// assert_eq!(1, 1);\n/// ```\n/// ```standalone_crate\n/// assert_eq!(1, 1);\n/// ```\npub fn n() -> i32 { 2 }\n",
            ),
        )],
        &[],
        "cargo test --workspace --no-run",
        "cargo test --workspace --no-fail-fast",
        &[],
    );
    assert!(
        out_multidoc.status.success(),
        "{}",
        String::from_utf8_lossy(&out_multidoc.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_multidoc.stdout), "none\n");

    let out_custom101 = run_case(
        "custom101",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[[test]]\nname = \"custom\"\nharness = false\n",
            ),
            ("src/lib.rs", lib),
            ("tests/custom.rs", "fn main() {}\n"),
        ],
        &[
            ("src/lib.rs", Some("pub fn n() -> i32 { 2 }\n")),
            (
                "tests/custom.rs",
                Some("fn main() { assert_eq!(probe::n(), 2); }\n"),
            ),
        ],
        &[],
        "cargo test --workspace --no-run",
        "cargo test --workspace --no-fail-fast",
        &[],
    );
    assert!(
        out_custom101.status.success(),
        "{}",
        String::from_utf8_lossy(&out_custom101.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_custom101.stdout), "fail\n");

    let out_symsrc = run_case(
        "symsrc",
        &[
            ("Cargo.toml", pkg),
            ("src/lib.rs", lib),
            ("support.rs", "#[test] fn ok() {}\n"),
        ],
        &[("src/lib.rs", Some("pub fn n() -> i32 { 2 }\n"))],
        &[("tests/it.rs", "../support.rs")],
        "cargo test --workspace --no-run",
        "cargo test --workspace --no-fail-fast",
        &[],
    );
    assert!(
        out_symsrc.status.success(),
        "{}",
        String::from_utf8_lossy(&out_symsrc.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_symsrc.stdout), "none\n");

    let out_samecrate = run_case(
        "samecrate",
        &[
            (
                "Cargo.toml",
                "[workspace]\nresolver = \"3\"\nmembers = [\"one\", \"two\"]\n",
            ),
            (
                "one/Cargo.toml",
                "[package]\nname = \"one\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nname = \"shared\"\n",
            ),
            (
                "two/Cargo.toml",
                "[package]\nname = \"two\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nname = \"shared\"\n",
            ),
            (
                "one/src/lib.rs",
                "/// ```\n/// assert_eq!(1, 1);\n/// ```\npub fn n() -> i32 { 1 }\n",
            ),
            (
                "two/src/lib.rs",
                "/// ```\n/// assert_eq!(1, 1);\n/// ```\npub fn n() -> i32 { 1 }\n",
            ),
        ],
        &[(
            "one/src/lib.rs",
            Some("/// ```\n/// assert_eq!(1, 1);\n/// ```\npub fn n() -> i32 { 2 }\n"),
        )],
        &[],
        "cargo test --workspace --no-run",
        "cargo test --workspace --no-fail-fast",
        &[],
    );
    assert!(
        out_samecrate.status.success(),
        "{}",
        String::from_utf8_lossy(&out_samecrate.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_samecrate.stdout), "none\n");
}
