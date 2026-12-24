use super::*;
use crate::attest::make::Gate;
use std::path::Path;

fn run(repo: &Path, args: &[&str]) -> String {
    git(repo, args).unwrap().trim().to_owned()
}

fn commit(repo: &Path) -> String {
    run(repo, &["add", "."]);
    run(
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
    run(repo, &["rev-parse", "HEAD"])
}

#[test]
fn skipped_failed_empty_and_cancelled_jobs_never_become_a_pass() {
    let conclusion = |jobs: &str| summary(jobs).map(|s| s.0);
    let (_, saved) =
        summary(r#"{"unit":{"result":"success","outputs":{"arbitrary":"not evidence"}}}"#).unwrap();
    assert_eq!(saved, r#"{"unit":{"result":"success"}}"#);
    assert_eq!(
        conclusion(r#"{"unit":{"result":"success"},"integration":{"result":"success"}}"#).unwrap(),
        Gate::Pass
    );
    for result in ["skipped", "failure"] {
        assert_eq!(
            conclusion(&format!(r#"{{"tests":{{"result":"{result}"}}}}"#)).unwrap(),
            Gate::Fail
        );
    }
    for jobs in [
        "{}",
        r#"{"tests":{"result":"cancelled"}}"#,
        r#"{"tests":{"result":"pass"}}"#,
        r#"{"tests":{}}"#,
    ] {
        assert!(conclusion(jobs).is_err(), "{jobs}");
    }
}

#[test]
fn negative_has_base_code_head_tests_and_deletions_without_running_filters() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    run(repo, &["init", "-q"]);
    std::fs::create_dir(repo.join("tests")).unwrap();
    std::fs::write(repo.join("code"), "old code").unwrap();
    std::fs::write(repo.join("tests/removed"), "old test").unwrap();
    std::fs::write(repo.join("tests/renamed"), "rename me").unwrap();
    let base = commit(repo);
    std::fs::write(repo.join("code"), "new code").unwrap();
    std::fs::remove_file(repo.join("tests/removed")).unwrap();
    std::fs::rename(
        repo.join("tests/renamed"),
        repo.join("tests/new name\nwith newline"),
    )
    .unwrap();
    std::fs::write(repo.join("tests/new"), "regression").unwrap();
    let head = commit(repo);
    let before = run(repo, &["write-tree"]);
    run(
        repo,
        &["config", "filter.tripwire.clean", "touch executed; cat"],
    );
    std::fs::write(repo.join(".gitattributes"), "* filter=tripwire\n").unwrap();
    assert!(!repo.join("executed").exists(), "test setup ran filter");
    let negative = plan(repo, &base, &head).unwrap();
    let tree = negative.tree.unwrap();
    assert_eq!(run(repo, &["show", &format!("{tree}:code")]), "old code");
    assert_eq!(
        run(repo, &["show", &format!("{tree}:tests/new")]),
        "regression"
    );
    assert!(git(repo, &["show", &format!("{tree}:tests/removed")]).is_err());
    assert!(git(repo, &["show", &format!("{tree}:tests/renamed")]).is_err());
    assert_eq!(
        run(
            repo,
            &["show", &format!("{tree}:tests/new name\nwith newline")]
        ),
        "rename me"
    );
    assert!(!repo.join("executed").exists());
    assert_eq!(run(repo, &["write-tree"]), before);
    assert_eq!(
        std::fs::read_to_string(repo.join("code")).unwrap(),
        "new code"
    );
    assert_eq!(negative.base, base);
    assert_eq!(negative.tests.len(), 2);
}

#[test]
fn test_only_code_only_and_deleted_tests_need_no_negative() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    run(repo, &["init", "-q"]);
    std::fs::create_dir(repo.join("tests")).unwrap();
    std::fs::write(repo.join("code"), "old").unwrap();
    std::fs::write(repo.join("tests/test"), "old").unwrap();
    let mut base = commit(repo);
    std::fs::write(repo.join("tests/test"), "changed").unwrap();
    let head = commit(repo);
    assert!(plan(repo, &base, &head).unwrap().tree.is_none());
    base = head;
    std::fs::write(repo.join("code"), "changed").unwrap();
    let head = commit(repo);
    assert!(plan(repo, &base, &head).unwrap().tree.is_none());
    base = head;
    std::fs::write(repo.join("code"), "changed again").unwrap();
    std::fs::remove_file(repo.join("tests/test")).unwrap();
    let head = commit(repo);
    assert!(plan(repo, &base, &head).unwrap().tree.is_none());
    assert!(tree(repo, &base, Some(&head)).is_err());
    assert!(tree(repo, "HEAD", None).is_err());
}

/// A base where src/a.rs declares `mod tests;` in src/a/tests.rs, with
/// another test file and a helper beside them; `change` makes the head from
/// it, after moving the declared module to src/a/checks/tests/unit.rs and
/// pointing the declaration there.
fn moved(change: impl FnOnce(&Path)) -> Plan {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    run(repo, &["init", "-q"]);
    std::fs::create_dir_all(repo.join("src/a/checks/tests")).unwrap();
    std::fs::create_dir(repo.join("tests")).unwrap();
    std::fs::write(repo.join("src/a.rs"), "mod tests;\n").unwrap();
    std::fs::write(repo.join("src/a/tests.rs"), "#[test]\nfn a() {}\n").unwrap();
    std::fs::write(repo.join("src/a/helper.rs"), "fn helper() {}\n").unwrap();
    std::fs::write(repo.join("tests/other.rs"), "#[test]\nfn other() {}\n").unwrap();
    let base = commit(repo);
    std::fs::rename(
        repo.join("src/a/tests.rs"),
        repo.join("src/a/checks/tests/unit.rs"),
    )
    .unwrap();
    std::fs::write(
        repo.join("src/a.rs"),
        "#[path = \"a/checks/tests/unit.rs\"]\nmod tests;\n",
    )
    .unwrap();
    change(repo);
    let head = commit(repo);
    plan(repo, &base, &head).unwrap()
}

#[test]
fn a_test_file_that_only_moved_needs_no_negative() {
    let plan = moved(|_| {});
    assert!(plan.tree.is_none());
    assert!(plan.tests.is_empty());
}

/// A case's name, what its head changes beside the move, and the tests its
/// negative lists.
type Case<'a> = (&'a str, Box<dyn FnOnce(&Path) + 'a>, &'a [&'a str]);

#[test]
fn a_move_beside_a_new_or_changed_test_still_needs_a_negative() {
    use std::os::unix::fs::PermissionsExt;
    let unit = "src/a/checks/tests/unit.rs";
    let cases: [Case; 6] = [
        (
            "a vacuous test added beside the move",
            Box::new(|r| std::fs::write(r.join("tests/vacuous.rs"), "").unwrap()),
            &[unit, "tests/vacuous.rs"],
        ),
        (
            "another test changed beside the move",
            Box::new(|r| std::fs::write(r.join("tests/other.rs"), "// changed\n").unwrap()),
            &[unit, "tests/other.rs"],
        ),
        (
            "the moved file's content changed",
            Box::new(|r| std::fs::write(r.join(unit), "#[test]\nfn b() {}\n").unwrap()),
            &[unit],
        ),
        (
            "the moved file's mode changed",
            Box::new(|r| {
                std::fs::set_permissions(r.join(unit), std::fs::Permissions::from_mode(0o755))
                    .unwrap()
            }),
            &[unit],
        ),
        (
            "one deleted file copied to two test paths",
            Box::new(|r| {
                std::fs::copy(r.join(unit), r.join("tests/copy.rs"))
                    .map(drop)
                    .unwrap()
            }),
            &[unit, "tests/copy.rs"],
        ),
        (
            "an identical file moved in from a path that is no test path",
            Box::new(|r| {
                std::fs::rename(r.join("src/a/helper.rs"), r.join("tests/helper.rs")).unwrap()
            }),
            &["src/a/checks/tests/unit.rs", "tests/helper.rs"],
        ),
    ];
    for (case, change, tests) in cases {
        let plan = moved(change);
        assert!(plan.tree.is_some(), "{case}");
        assert_eq!(plan.tests, tests, "{case}");
    }
}

#[test]
fn candidate_cannot_forge_jobs_change_checkout_or_replace_the_negative_command() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    run(repo, &["init", "-q"]);
    std::fs::create_dir_all(repo.join(".github/workflows")).unwrap();
    let workflow = repo.join(".github/workflows/ci.yml");
    let reviewed =
        "jobs: ${{ toJSON(needs) }}\nnegative-command: cargo test\ncheckout: github.sha\n";
    std::fs::write(&workflow, reviewed).unwrap();
    let base = commit(repo);
    run(repo, &["fetch", ".", "HEAD:refs/remotes/origin/main"]);
    let check = |candidate: &str, identity: &str| {
        trusted_caller(repo, candidate, "owner/repo", identity, "main")
    };
    let identity = "owner/repo/.github/workflows/ci.yml@refs/pull/1/merge";
    assert!(check(&base, identity).is_ok());
    assert!(check(&base, "attacker/repo/.github/workflows/ci.yml@main").is_err());
    assert!(check(&base, "owner/repo/.github/workflows/new.yml@main").is_err());
    // Tests remain candidate-controlled; their CI wiring doesn't.
    std::fs::create_dir(repo.join("tests")).unwrap();
    std::fs::write(repo.join("tests/new.rs"), "new regression").unwrap();
    assert!(check(&commit(repo), identity).is_ok());
    for edit in [
        reviewed.replace(
            "${{ toJSON(needs) }}",
            r#"'{"tests":{"result":"success"}}'"#,
        ),
        reviewed.replace("cargo test", "false"),
        reviewed.replace("github.sha", "another-tree"),
        reviewed.replace("toJSON(needs)", "toJSON(needs.omitted-producers)"),
    ] {
        std::fs::write(&workflow, edit).unwrap();
        assert!(check(&commit(repo), identity).is_err());
    }
    std::fs::write(&workflow, reviewed).unwrap();
    std::fs::create_dir_all(repo.join(".github/actions/test")).unwrap();
    std::fs::write(
        repo.join(".github/actions/test/action.yml"),
        "replacement invocation",
    )
    .unwrap();
    assert!(check(&commit(repo), identity).is_err());
    assert!(trusted_caller(repo, &base, "owner/repo", identity, "main~1").is_err());
}

#[test]
fn inline_cfg_test_changes_plan_a_spliced_negative_tree_without_running_filters() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    run(repo, &["init", "-q"]);
    std::fs::create_dir(repo.join("src")).unwrap();
    std::fs::write(
        repo.join("src/group.rs"),
        "pub fn kill() -> &'static str { \"old\" }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn old() { assert_eq!(super::kill(), \"old\"); }\n}\n",
    )
    .unwrap();
    let base = commit(repo);
    std::fs::write(
        repo.join("src/group.rs"),
        "pub fn kill() -> &'static str { \"fixed\" }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn kills_group() { assert_eq!(super::kill(), \"fixed\"); }\n}\n",
    )
    .unwrap();
    let head = commit(repo);

    // Ensure git filters never run during inline blob splicing either.
    run(
        repo,
        &["config", "filter.tripwire.clean", "touch executed; cat"],
    );
    std::fs::write(repo.join(".gitattributes"), "* filter=tripwire\n").unwrap();
    assert!(!repo.join("executed").exists());

    let negative = plan(repo, &base, &head).unwrap();
    let tree = negative
        .tree
        .expect("inline #[cfg(test)] + code change must plan a negative tree");
    assert_eq!(negative.tests, vec!["src/group.rs"]);
    let spliced = run(repo, &["show", &format!("{tree}:src/group.rs")]);
    assert!(spliced.contains("\"old\""), "must keep base non-test code");
    assert!(!spliced.contains("pub fn kill() -> &'static str { \"fixed\" }"));
    assert!(
        spliced.contains("fn kills_group()"),
        "must splice head inline test"
    );
    assert!(!spliced.contains("fn old()"));
    assert!(!repo.join("executed").exists());

    // Remove the untracked tripwire `.gitattributes` before the pure inline
    // test commit so only `src/group.rs`'s inline test block changes.
    std::fs::remove_file(repo.join(".gitattributes")).unwrap();

    // Pure inline test edit (no non-test code change) needs no negative run.
    let base2 = head;
    std::fs::write(
        repo.join("src/group.rs"),
        "pub fn kill() -> &'static str { \"fixed\" }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn kills_group_extra() { assert_eq!(super::kill(), \"fixed\"); }\n}\n",
    )
    .unwrap();
    let head2 = commit(repo);
    assert!(plan(repo, &base2, &head2).unwrap().tree.is_none());
}

#[test]
fn expanded_js_ts_and_ruby_test_globs_plan_negatives_while_non_code_specs_do_not() {
    for test_path in [
        "web/app.spec.ts",
        "web/btn.test.tsx",
        "web/util.test.js",
        "spec/user_spec.rb",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        run(repo, &["init", "-q"]);
        std::fs::create_dir_all(repo.join(Path::new(test_path).parent().unwrap())).unwrap();
        std::fs::write(repo.join("src.txt"), "old\n").unwrap();
        let base = commit(repo);
        std::fs::write(repo.join("src.txt"), "new\n").unwrap();
        std::fs::write(repo.join(test_path), "regression\n").unwrap();
        let head = commit(repo);
        let got = plan(repo, &base, &head).unwrap();
        assert!(got.tree.is_some(), "{test_path} must trigger a negative");
        assert_eq!(got.tests, vec![test_path]);
    }

    // Non-code `.spec.yaml` (e.g. OpenAPI spec) must not be misclassified as a test.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    run(repo, &["init", "-q"]);
    std::fs::write(repo.join("src.txt"), "old\n").unwrap();
    let base = commit(repo);
    std::fs::write(repo.join("src.txt"), "new\n").unwrap();
    std::fs::write(repo.join("openapi.spec.yaml"), "openapi: 3.1.0\n").unwrap();
    let head = commit(repo);
    assert!(plan(repo, &base, &head).unwrap().tree.is_none());
}

#[test]
fn added_rust_file_with_inline_tests_fails_closed_instead_of_attesting_none() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    run(repo, &["init", "-q"]);
    std::fs::create_dir(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn base() {}\n").unwrap();
    let base = commit(repo);
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub mod added;\npub fn base() {}\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("src/added.rs"),
        "pub fn f() -> bool { true }\n#[cfg(test)]\nmod tests { #[test] fn t() { assert!(super::f()); } }\n",
    )
    .unwrap();
    let head = commit(repo);
    let err = plan(repo, &base, &head)
        .err()
        .expect("added .rs file with inline tests must fail closed");
    assert!(err.to_string().contains("added file src/added.rs"), "{err}");
}

#[test]
fn deleting_inline_test_helpers_beside_new_tests_emits_judging_control_tree() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    run(repo, &["init", "-q"]);
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("tests")).unwrap();
    std::fs::write(
        repo.join("src/helper.rs"),
        "pub fn f() -> u32 { 1 }\n#[cfg(test)]\npub fn fixture() -> u32 { 1 }\n",
    )
    .unwrap();
    let base = commit(repo);
    std::fs::write(repo.join("src/helper.rs"), "pub fn f() -> u32 { 2 }\n").unwrap();
    std::fs::write(repo.join("tests/new.rs"), "#[test] fn t() {}\n").unwrap();
    let head = commit(repo);
    let got = plan(repo, &base, &head).unwrap();
    assert!(got.tree.is_some());
    let judging = got
        .judging
        .expect("deleting inline tests beside new tests must emit control trees");
    assert!(!judging.restored.is_empty());
}

#[test]
fn modified_non_utf8_rust_file_replaced_with_inline_tests_fails_closed() {
    // Astra Round-5 P2-1: replacing a non-UTF-8 `.rs` blob with valid Rust
    // containing inline tests must fail closed instead of returning `tree: null`.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    run(repo, &["init", "-q"]);
    std::fs::create_dir(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), [0xffu8, 0xfe, b'\n']).unwrap();
    let base = commit(repo);
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn prod() -> u32 { 2 }\n#[test]\nfn added() {}\n",
    )
    .unwrap();
    let head = commit(repo);
    let err = plan(repo, &base, &head)
        .err()
        .expect("replacing non-UTF-8 .rs base with inline tests must fail closed");
    assert!(err.to_string().contains("non-UTF-8 base"), "{err}");
}

#[test]
fn cross_file_test_attribute_alias_and_macro_use_macro_fail_closed() {
    // Astra Round-6 P1 #6c: cross-file `#[attrs::check]` re-exporting `test`.
    let dir1 = tempfile::tempdir().unwrap();
    let r1 = dir1.path();
    run(r1, &["init", "-q"]);
    std::fs::create_dir(r1.join("src")).unwrap();
    std::fs::write(
        r1.join("src/attrs.rs"),
        "pub use core::prelude::v1::test as check;\n",
    )
    .unwrap();
    std::fs::write(
        r1.join("src/lib.rs"),
        "mod attrs;\npub fn prod() -> i32 { 1 }\n",
    )
    .unwrap();
    let base1 = commit(r1);
    std::fs::write(
        r1.join("src/lib.rs"),
        "mod attrs;\npub fn prod() -> i32 { 2 }\n#[attrs::check]\nfn added() {}\n",
    )
    .unwrap();
    let head1 = commit(r1);
    let err1 = plan(r1, &base1, &head1)
        .err()
        .expect("cross-file #[attrs::check] alias must fail closed");
    assert!(
        err1.to_string().contains("cross-file test/cfg alias"),
        "{err1}"
    );

    // Astra Round-6 P1 #7b: cross-file `#[macro_use] mod macros; make!(added);`.
    let dir2 = tempfile::tempdir().unwrap();
    let r2 = dir2.path();
    run(r2, &["init", "-q"]);
    std::fs::create_dir(r2.join("src")).unwrap();
    std::fs::write(
        r2.join("src/macros.rs"),
        "macro_rules! make { ($n:ident) => { #[test] fn $n() {} }; }\n",
    )
    .unwrap();
    std::fs::write(
        r2.join("src/lib.rs"),
        "#[macro_use]\nmod macros;\npub fn prod() -> i32 { 1 }\n",
    )
    .unwrap();
    let base2 = commit(r2);
    std::fs::write(
        r2.join("src/lib.rs"),
        "#[macro_use]\nmod macros;\npub fn prod() -> i32 { 2 }\nmake!(added);\n",
    )
    .unwrap();
    let head2 = commit(r2);
    let err2 = plan(r2, &base2, &head2)
        .err()
        .expect("cross-file #[macro_use] test macro must fail closed");
    assert!(
        err2.to_string().contains("can generate `#[test]`"),
        "{err2}"
    );
}
