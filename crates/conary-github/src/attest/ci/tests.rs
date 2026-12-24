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

    // Astra Round-7 P1 #4: cross-file `#[cfg_attr(test, attrs::check)]` and
    // transitive `use attrs::check as examine; #[examine]` fail closed.
    for head_code in [
        "mod attrs;\npub fn prod() -> i32 { 2 }\n#[cfg_attr(test, attrs::check)]\nfn added() {}\n",
        "mod attrs;\nuse attrs::check as examine;\npub fn prod() -> i32 { 2 }\n#[examine]\nfn added() {}\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/attrs.rs"),
            "pub use core::prelude::v1::test as check;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod attrs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), head_code).unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "cross-file alias must fail closed: {head_code}"
        );
    }

    // Astra Round-7 P1 #5b: sibling `make!` forwarding to `inner!` which emits `#[test]`.
    let dir3 = tempfile::tempdir().unwrap();
    let r3 = dir3.path();
    run(r3, &["init", "-q"]);
    std::fs::create_dir(r3.join("src")).unwrap();
    std::fs::write(
        r3.join("src/macros.rs"),
        "macro_rules! inner { ($n:ident) => { #[test] fn $n() {} }; }\nmacro_rules! make { ($n:ident) => { inner!($n); }; }\n",
    )
    .unwrap();
    std::fs::write(
        r3.join("src/lib.rs"),
        "#[macro_use]\nmod macros;\npub fn prod() -> i32 { 1 }\n",
    )
    .unwrap();
    let b3 = commit(r3);
    std::fs::write(
        r3.join("src/lib.rs"),
        "#[macro_use]\nmod macros;\npub fn prod() -> i32 { 2 }\nmake!(added);\n",
    )
    .unwrap();
    let h3 = commit(r3);
    assert!(plan(r3, &b3, &h3).is_err());

    // Astra Round-7 P1 #6: flipping `#[cfg(windows)] mod cases;` to `#[cfg(unix)] mod cases;`
    // activating an unchanged `cases.rs` containing `#[test]` fails closed.
    let dir4 = tempfile::tempdir().unwrap();
    let r4 = dir4.path();
    run(r4, &["init", "-q"]);
    std::fs::create_dir(r4.join("src")).unwrap();
    std::fs::write(r4.join("src/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
    std::fs::write(
        r4.join("src/lib.rs"),
        "#[cfg(windows)]\nmod cases;\npub fn prod() -> i32 { 1 }\n",
    )
    .unwrap();
    let b4 = commit(r4);
    std::fs::write(
        r4.join("src/lib.rs"),
        "#[cfg(unix)]\nmod cases;\npub fn prod() -> i32 { 2 }\n",
    )
    .unwrap();
    let h4 = commit(r4);
    let err4 = plan(r4, &b4, &h4)
        .err()
        .expect("flipping external mod cfg activating unchanged test file must fail closed");
    assert!(err4.to_string().contains("activates file"), "{err4}");

    // Astra Round-7 P2 #10: local non-test `macro_rules! make` in `lib.rs` must
    // NOT be rejected because an unrelated unreferenced sibling file defines a
    // test-generating `macro_rules! make`.
    let dir5 = tempfile::tempdir().unwrap();
    let r5 = dir5.path();
    run(r5, &["init", "-q"]);
    std::fs::create_dir(r5.join("src")).unwrap();
    std::fs::write(
        r5.join("src/unrelated.rs"),
        "macro_rules! make { ($n:ident) => { #[test] fn $n() {} }; }\n",
    )
    .unwrap();
    std::fs::write(
        r5.join("src/lib.rs"),
        "macro_rules! make { ($n:ident) => { pub fn $n() -> i32 { 1 } }; }\nmake!(prod);\n",
    )
    .unwrap();
    let b5 = commit(r5);
    std::fs::write(
        r5.join("src/lib.rs"),
        "macro_rules! make { ($n:ident) => { pub fn $n() -> i32 { 2 } }; }\nmake!(prod);\n",
    )
    .unwrap();
    let h5 = commit(r5);
    assert!(
        plan(r5, &b5, &h5).unwrap().tree.is_none(),
        "local non-test macro should not collide with unrelated sibling file"
    );
}

#[test]
fn round8_cross_file_regressions_shadowed_attrs_macros_external_mods_include_and_inert_clippy() {
    // P1-2: `src/tokio.rs` exporting `test as check` + `mod tokio; #[tokio::check]` fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/tokio.rs"),
            "pub use core::prelude::v1::test as check;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod tokio;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod tokio;\npub fn prod() -> i32 { 2 }\n#[tokio::check]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "shadowed #[tokio::check] must fail closed"
        );
    }

    // P1-3: imported test generator invoked BEFORE a later local `macro_rules! make`
    // AND invoked via a local wrapper `wrap!() => make!(added)` both fail closed.
    for head_lib in [
        "#[macro_use]\nmod macros;\nmake!(added);\nmacro_rules! make { () => {}; }\npub fn prod() -> i32 { 2 }\n",
        "#[macro_use]\nmod macros;\nmacro_rules! wrap { () => { make!(added); }; }\nwrap!();\npub fn prod() -> i32 { 2 }\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/macros.rs"),
            "macro_rules! make { ($n:ident) => { #[test] fn $n() {} }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[macro_use]\nmod macros;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), head_lib).unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "macro bypass must fail closed: {head_lib}"
        );
    }

    // P1-4a: renamed exported macro `use crate::make as build; build!(added);` fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/macros.rs"),
            "#[macro_export]\nmacro_rules! make { ($n:ident) => { #[test] fn $n() {} }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod macros;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod macros;\nuse crate::make as build;\npub fn prod() -> i32 { 2 }\nbuild!(added);\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "renamed test macro must fail closed"
        );
    }

    // P1-4b: parent-to-child lexical macro inheritance (`src/lib.rs` defines
    // `macro_rules! make` before `mod child;`, `src/child.rs` calls `make!(added);`).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! make { ($n:ident) => { #[test] fn $n() {} }; }\nmod child;\n",
        )
        .unwrap();
        std::fs::write(r.join("src/child.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/child.rs"),
            "pub fn prod() -> i32 { 2 }\nmake!(added);\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "parent-inherited test macro in child module must fail closed"
        );
    }

    // P1-5a: flip `#[cfg(windows)] mod cases;` -> `#[cfg(unix)] mod cases;` AND
    // add a comment to `cases.rs`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg(windows)]\nmod cases;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/cases.rs"), "// touch\n#[test]\nfn added() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg(unix)]\nmod cases;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "comment-edited activated mod must fail closed"
        );
    }

    // P1-5b: transitive activation `lib.rs` -> `suite.rs` -> `suite/cases.rs`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/suite")).unwrap();
        std::fs::write(r.join("src/suite.rs"), "mod cases;\n").unwrap();
        std::fs::write(r.join("src/suite/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg(windows)]\nmod suite;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg(unix)]\nmod suite;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "transitive external mod activation must fail closed"
        );
    }

    // P1-5c: activating an enclosing inline `mod` containing unchanged `mod cases;`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/inner")).unwrap();
        std::fs::write(r.join("src/inner/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg(windows)]\nmod inner { mod cases; }\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg(unix)]\nmod inner { mod cases; }\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "enclosing inline mod cfg flip must fail closed"
        );
    }

    // P1-5d: newly added `src/suite.rs` declaring an existing test-bearing child.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/suite")).unwrap();
        std::fs::write(r.join("src/suite/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/suite.rs"), "mod cases;\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod suite;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "added suite declaring existing test mod must fail closed"
        );
    }

    // P1-5e: `#[cfg_attr(unix, path = "cases.rs")]` and `#[path = "../cases.rs"]`.
    for (sub_path, mod_decl) in [
        (
            "src/lib.rs",
            "#[cfg_attr(unix, path = \"cases.rs\")]\nmod c;\npub fn prod() -> i32 { 2 }\n",
        ),
        (
            "src/sub/mod.rs",
            "#[path = \"../cases.rs\"]\nmod c;\npub fn prod() -> i32 { 2 }\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/sub")).unwrap();
        std::fs::write(r.join("src/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(r.join(sub_path), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join(sub_path), mod_decl).unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "path-attr activation must fail closed: {mod_decl}"
        );
    }

    // P1-6: adding `include!("cases.rs");` pulls in unchanged test file -> fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\ninclude!(\"cases.rs\");\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "item-level include! must fail closed"
        );
    }

    // P2-10: production-only edit using inert `#[clippy::check]` alongside an
    // unreferenced `src/unrelated.rs` exporting `test as check` must NOT fail.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/unrelated.rs"),
            "pub use core::prelude::v1::test as check;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[clippy::check]\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[clippy::check]\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).unwrap().tree.is_none(),
            "inert #[clippy::check] must not collide with unreferenced src/unrelated.rs"
        );
    }
}

#[test]
fn round9_cross_file_and_cargo_regressions() {
    // P1-2: `pub use core::prelude::v1::test as arg;` + `use attrs::arg; #[arg] fn added() {}` fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/attrs.rs"),
            "pub use core::prelude::v1::test as arg;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod attrs;\nuse attrs::arg;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod attrs;\nuse attrs::arg;\npub fn prod() -> i32 { 2 }\n#[arg]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "#[arg] test alias must fail closed"
        );
    }

    // P1-3c: parent macro reaching child through `#[path = "child.rs"]` outside inferred hierarchy.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/parent")).unwrap();
        std::fs::write(
            r.join("src/parent/mod.rs"),
            "macro_rules! make { ($n:ident) => { #[test] fn $n() {} }; }\n#[path = \"../child.rs\"]\nmod child;\n",
        )
        .unwrap();
        std::fs::write(r.join("src/child.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/child.rs"),
            "pub fn prod() -> i32 { 2 }\nmake!(added);\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "parent macro reaching child via #[path] must fail closed"
        );
    }

    // P1-4a: cross-file `pub use core::include as pull;` + `loaders::pull!("cases.rs")` fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/loaders.rs"), "pub use core::include as pull;\n").unwrap();
        std::fs::write(r.join("src/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod loaders;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod loaders;\npub fn prod() -> i32 { 2 }\nloaders::pull!(\"cases.rs\");\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "cross-file include alias must fail closed"
        );
    }

    // P1-5: activated unchanged module containing imported test generator OR
    // cross-file test attribute alias fails closed.
    for target_src in ["make!(added);\n", "#[crate::attrs::check]\nfn added() {}\n"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/attrs.rs"),
            "pub use core::prelude::v1::test as check;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/macros.rs"),
            "macro_rules! make { ($n:ident) => { #[test] fn $n() {} }; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/cases.rs"), target_src).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub mod attrs;\n#[macro_use]\nmod macros;\n#[cfg(windows)]\nmod cases;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "pub mod attrs;\n#[macro_use]\nmod macros;\n#[cfg(unix)]\nmod cases;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "activated external mod cross-file ref must fail closed: {target_src}"
        );
    }

    // P1-6a: duplicate mutually exclusive module declarations must not overwrite each other.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/ok.rs"), "pub fn x() {}\n").unwrap();
        std::fs::write(r.join("src/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg(windows)]\n#[path = \"cases.rs\"]\nmod m;\n#[cfg(unix)]\n#[path = \"ok.rs\"]\nmod m;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg(unix)]\n#[path = \"cases.rs\"]\nmod m;\n#[cfg(windows)]\n#[path = \"ok.rs\"]\nmod m;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "duplicate mutually exclusive mod declarations must fail closed"
        );
    }

    // P1-6b & 6c: `#[path = "other"] mod inner { mod cases; }` and `#[path = "cases.inc"] mod cases;`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/other")).unwrap();
        std::fs::write(r.join("src/other/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"other\"]\nmod inner { mod cases; }\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "inline #[path] parent redirecting child mod must fail closed"
        );
    }
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.inc"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"cases.inc\"]\nmod cases;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "non-.rs #[path = \"cases.inc\"] mod must fail closed"
        );
    }

    // P1-8: Cargo.toml `[[test]]` with `path = "src/cases.inc"` and `[features] default = [...]`
    // fail closed, while pure version/dependency bumps still return `tree: None`.
    for (label, head_toml, should_err) in [
        (
            "[[test]] custom path",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[[test]]\nname = \"c\"\npath = \"src/cases.inc\"\n",
            true,
        ),
        (
            "default feature enable",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[features]\ndefault = [\"extra\"]\nextra = []\n",
            true,
        ),
        (
            "pure metadata bump",
            "[package]\nname = \"demo\"\nversion = \"0.2.0\"\n\n[features]\ndefault = []\nextra = []\n",
            false,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[features]\ndefault = []\nextra = []\n",
        )
        .unwrap();
        std::fs::write(r.join("src/cases.inc"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("Cargo.toml"), head_toml).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        let res = plan(r, &b, &h);
        if should_err {
            assert!(res.is_err(), "{label}: expected Err");
        } else {
            assert!(
                res.unwrap().tree.is_none(),
                "{label}: pure metadata bump should not fail"
            );
        }
    }

    // P2: adding `#[cfg(test)] mod tests;` + new `src/tests.rs` + production
    // change produces a negative tree containing BOTH `src/tests.rs` AND the
    // spliced `#[cfg(test)] mod tests;` in `src/lib.rs`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod tests;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/tests.rs"),
            "#[test]\nfn added() { assert_eq!(super::prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let got = plan(r, &b, &h).unwrap();
        let neg_tree = got.tree.expect("must emit negative tree");
        let neg_lib = String::from_utf8(
            std::process::Command::new("git")
                .args([
                    "-C",
                    r.to_str().unwrap(),
                    "cat-file",
                    "blob",
                    &format!("{neg_tree}:src/lib.rs"),
                ])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert!(neg_lib.contains("pub fn prod() -> i32 { 1 }"), "{neg_lib}");
        assert!(neg_lib.contains("mod tests;"), "{neg_lib}");
    }
}

#[test]
fn round10_non_rs_sources_cargo_profiles_build_rs_and_e0583_splice_guard() {
    // P1-3a: adding a test to an already-referenced `#[path = "cases.inc"]` target
    // produces a negative tree instead of `tree: None`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"cases.inc\"]\nmod cases;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn helper() {}\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"cases.inc\"]\nmod cases;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn helper() {}\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        let got = plan(r, &b, &h).unwrap();
        assert!(
            got.tree.is_some(),
            "modified #[path] .inc test must emit negative tree"
        );
    }

    // P1-3b: adding a test to an existing `include!("cases.inc")` target.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "include!(\"cases.inc\");\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn helper() {}\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "include!(\"cases.inc\");\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn helper() {}\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        let got = plan(r, &b, &h).unwrap();
        assert!(
            got.tree.is_some(),
            "modified include! .inc test must emit negative tree"
        );
    }

    // P1-3c: adding a test to an existing Cargo `[lib] path = "src/crate.inc"` target.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[lib]\npath = \"src/crate.inc\"\n",
        )
        .unwrap();
        std::fs::write(r.join("src/crate.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/crate.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        let got = plan(r, &b, &h).unwrap();
        assert!(
            got.tree.is_some(),
            "modified Cargo [lib] .inc target must emit negative tree"
        );
    }

    // P1-3d: unchanged `src/attrs.inc` exporting `test as arg` must still be indexed by RepoScan.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/attrs.inc"),
            "pub use core::prelude::v1::test as arg;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"attrs.inc\"]\nmod attrs;\nuse attrs::arg;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"attrs.inc\"]\nmod attrs;\nuse attrs::arg;\npub fn prod() -> i32 { 2 }\n#[arg]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "unchanged attrs.inc alias must fail closed"
        );
    }

    // P1-5a: adding `[profile.test] debug-assertions = false` fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[profile.test]\ndebug-assertions = false\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "[profile.test] edit must fail closed"
        );
    }

    // P1-5b: deleting `.cargo/config.toml` fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join(".cargo")).unwrap();
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join(".cargo/config.toml"),
            "[build]\nrustflags = [\"--cfg\", \"suppress\"]\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::remove_file(r.join(".cargo/config.toml")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "deleting .cargo/config.toml must fail closed"
        );
    }

    // P1-5c: adding `build.rs` emitting `cargo::rustc-cfg=extra` fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("build.rs"),
            "fn main() { println!(\"cargo::rustc-cfg=extra\"); }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(plan(r, &b, &h).is_err(), "adding build.rs must fail closed");
    }

    // P1-6a: splicing newly declared `#[cfg(test)] mod helper;` when `src/helper.rs`
    // is a newly added non-test file (absent on base) fails closed instead of
    // producing a broken E0583 negative tree.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/helper.rs"), "pub fn h() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod helper;\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        let err = plan(r, &b, &h)
            .err()
            .expect("splicing mod helper without base file must fail closed");
        assert!(err.to_string().contains("E0583"), "{err}");
    }
}

#[test]
fn round11_non_rs_edge_variants_include_macros_custom_build_and_nested_e0583() {
    // P1-2a: `include!(concat!("cases", ".inc"));` + editing `src/cases.inc` fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "include!(concat!(\"cases\", \".inc\"));\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn helper() {}\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "include!(concat!(\"cases\", \".inc\"));\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn helper() {}\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "non-literal include!(concat!()) with non-.rs edit must fail closed"
        );
    }

    // P1-2b: `use std::include as load; load!("cases.inc");` discovers `cases.inc`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "use std::include as load;\nload!(\"cases.inc\");\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn helper() {}\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "use std::include as load;\nload!(\"cases.inc\");\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn helper() {}\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).unwrap().tree.is_some(),
            "aliased load!(\"cases.inc\") must discover and plan cases.inc"
        );
    }

    // P1-2c: `#[cfg(test)] mod checks { #[path = "cases.inc"] mod cases; }` discovers `cases.inc`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/checks")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 1 }\n#[cfg(test)]\nmod checks { #[path = \"cases.inc\"] mod cases; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/checks/cases.inc"), "pub fn helper() {}\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod checks { #[path = \"cases.inc\"] mod cases; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/checks/cases.inc"),
            "pub fn helper() {}\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).unwrap().tree.is_some(),
            "nested #[cfg(test)] mod #[path = \"cases.inc\"] must discover cases.inc"
        );
    }

    // P1-2d: Cargo `[lib]` with quoted `"path" = "src/crate.inc"` discovers `src/crate.inc`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[lib]\n\"path\" = \"src/crate.inc\"\n",
        )
        .unwrap();
        std::fs::write(r.join("src/crate.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/crate.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).unwrap().tree.is_some(),
            "quoted Cargo [lib] \"path\" = \"src/crate.inc\" must be discovered"
        );
    }

    // P1-3: macros imported via `include!("defs.rs");` are reachable in RepoScan.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! gen_case { () => { #[test] fn added() {} }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "include!(\"defs.rs\");\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "include!(\"defs.rs\");\npub fn prod() -> i32 { 2 }\ngen_case!();\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "test-generating macro imported via include! must fail closed"
        );
    }

    // P1-4: custom manifest-declared `[package] build = "tools/setup.rs"` fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::create_dir(r.join("tools")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nbuild = \"tools/setup.rs\"\n",
        )
        .unwrap();
        std::fs::write(r.join("tools/setup.rs"), "fn main() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("tools/setup.rs"),
            "fn main() { println!(\"cargo::rustc-cfg=extra\"); }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "modifying custom build script tools/setup.rs must fail closed"
        );
    }

    // P1-5: nested `#[cfg(test)] mod checks { mod helper; #[test] fn check() {} }`
    // with new non-test `src/checks/helper.rs` fails closed (E0583 guard).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/checks")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/checks/helper.rs"), "pub fn h() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod checks { mod helper; #[test] fn check() { assert!(true); } }\n",
        )
        .unwrap();
        let h = commit(r);
        let err = plan(r, &b, &h)
            .err()
            .expect("nested mod helper inside #[cfg(test)] mod checks must fail closed");
        assert!(err.to_string().contains("E0583"), "{err}");
    }
}

#[test]
fn round12_toml_multiline_cross_file_includes_bidirectional_macros_build_helpers_and_transitive_e0583()
 {
    // P1-1a: `path = """src/crate.inc"""` in `[lib]` discovers `src/crate.inc`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[lib]\npath = \"\"\"src/crate.inc\"\"\"\n",
        )
        .unwrap();
        std::fs::write(r.join("src/crate.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/crate.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).unwrap().tree.is_some(),
            "multiline TOML [lib] path must discover src/crate.inc"
        );
    }

    // P1-1b: `build = """tools/setup.rs"""` discovers custom build script.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::create_dir(r.join("tools")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nbuild = \"\"\"tools/setup.rs\"\"\"\n",
        )
        .unwrap();
        std::fs::write(r.join("tools/setup.rs"), "fn main() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("tools/setup.rs"),
            "fn main() { println!(\"cargo::rustc-cfg=extra\"); }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "multiline TOML build script edit must fail closed"
        );
    }

    // P1-1c: adding `"extra"` on a continuation line of a multiline `features` array fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[dependencies.foo]\nversion = \"1\"\nfeatures = [\n  \"base\",\n]\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[dependencies.foo]\nversion = \"1\"\nfeatures = [\n  \"base\",\n  \"extra\",\n]\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "multiline features continuation line must fail closed"
        );
    }

    // P1-2a: cross-file `pub use std::include as load;` + `alias::load!("cases.inc");`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/alias.rs"), "pub use std::include as load;\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod alias;\nalias::load!(\"cases.inc\");\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn h() {}\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn h() { let _ = 1; }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).unwrap().tree.is_some(),
            "cross-file alias::load!(\"cases.inc\") must discover cases.inc"
        );
    }

    // P1-2b: existing `macro_rules!` wrapper around `include!`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! inc { ($p:literal) => { include!($p); }; }\ninc!(\"cases.inc\");\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn h() {}\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn h() { let _ = 1; }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        let res = plan(r, &b, &h);
        assert!(
            res.is_err() || res.unwrap().tree.is_some(),
            "macro-wrapped include!(\"cases.inc\") must plan or fail closed"
        );
    }

    // P1-3: caller `dispatch.rs` defines `macro_rules! gen_case` BEFORE `include!("calls.rs");`,
    // and PR adds `gen_case!();` inside `calls.rs`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/dispatch.rs"),
            "macro_rules! gen_case { () => { #[test] fn added() {} }; }\ninclude!(\"calls.rs\");\n",
        )
        .unwrap();
        std::fs::write(r.join("src/calls.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "mod dispatch;\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/calls.rs"),
            "pub fn prod() -> i32 { 2 }\ngen_case!();\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "macro defined in caller before include! must be reachable in included file"
        );
    }

    // P1-4: unchanged `build.rs` with `mod config;`, PR edits `config.rs` to emit `cargo::rustc-cfg=extra`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("build.rs"),
            "mod config;\nfn main() { config::setup(); }\n",
        )
        .unwrap();
        std::fs::write(r.join("config.rs"), "pub fn setup() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("config.rs"),
            "pub fn setup() { println!(\"cargo::rustc-cfg=extra\"); }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "editing build.rs helper module config.rs must fail closed"
        );
    }

    // P1-5: spliced `#[cfg(test)] mod checks { mod helper; ... }` -> existing
    // `src/checks/helper.rs` -> `mod child;` -> newly added non-test `src/checks/helper/child.rs`
    // must fail closed (transitive E0583 guard).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/checks/helper")).unwrap();
        std::fs::write(r.join("src/checks/helper.rs"), "mod child;\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/checks/helper/child.rs"), "pub fn c() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod checks { mod helper; #[test] fn check() { assert!(true); } }\n",
        )
        .unwrap();
        let h = commit(r);
        let err = plan(r, &b, &h)
            .err()
            .expect("transitive missing child module in spliced mod must fail closed");
        assert!(err.to_string().contains("E0583"), "{err}");
    }
}

#[test]
fn round13_macro_inputs_reexports_build_unresolved_toml_quirks_nested_main_and_include_e0583() {
    // P1-1: nested macro input `items! { include!("cases.inc"); }` discovers `cases.inc`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! items { ($($t:tt)*) => { $($t)* }; }\nitems! { include!(\"cases.inc\"); }\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn h() {}\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn h() { let _ = 1; }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).unwrap().tree.is_some(),
            "include! nested inside macro invocation input must discover cases.inc"
        );
    }

    // P1-2: changing `pub use crate::noop as make` to re-export a test generator OR `std::include`
    // activates an UNCHANGED caller `alias::make!()` -> fails closed.
    for new_alias in [
        "pub use crate::gen_test as make;\n",
        "pub use std::include as make;\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "#[macro_export]\nmacro_rules! noop { ($($t:tt)*) => {}; }\n#[macro_export]\nmacro_rules! gen_test { ($($t:tt)*) => { #[test] fn added() {} }; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/alias.rs"), "pub use crate::noop as make;\n").unwrap();
        std::fs::write(r.join("src/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(
            r.join("src/caller.rs"),
            "crate::alias::make!(\"cases.rs\");\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub mod alias;\nmod caller;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/alias.rs"), new_alias).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub mod alias;\nmod caller;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "changed re-export activating unchanged caller must fail closed: {new_alias}"
        );
    }

    // P1-3: unchanged `build.rs` using `include!(concat!("config", ".rs"))` fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("build.rs"),
            "include!(concat!(\"config\", \".rs\"));\nfn main() { setup(); }\n",
        )
        .unwrap();
        std::fs::write(r.join("config.rs"), "fn setup() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("config.rs"),
            "fn setup() { println!(\"cargo::rustc-cfg=extra\"); }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "unresolved build.rs include! must fail closed"
        );
    }

    // P1-4 + P2-1: UTF-8 BOM, `\xNN` escapes, `[project]` table, UTF-8 `'''café'''`,
    // and `edition` change ("2015" -> "2018") all handled cleanly without panic.
    for (label, base_toml, head_toml, edit_setup) in [
        (
            "BOM + [project] + \\xNN build script + UTF-8 literal",
            "\u{feff}[project]\nname = \"demo\"\nversion = \"0.1.0\"\ndescription = '''caf\u{00e9}'''\nbuild = \"tools/\\x73etup.rs\"\n",
            "\u{feff}[project]\nname = \"demo\"\nversion = \"0.1.0\"\ndescription = '''caf\u{00e9}'''\nbuild = \"tools/\\x73etup.rs\"\n",
            true,
        ),
        (
            "edition 2015 -> 2018",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2015\"\n",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2018\"\n",
            false,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::create_dir(r.join("tools")).unwrap();
        std::fs::write(r.join("Cargo.toml"), base_toml).unwrap();
        std::fs::write(r.join("tools/setup.rs"), "fn main() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("Cargo.toml"), head_toml).unwrap();
        if edit_setup {
            std::fs::write(
                r.join("tools/setup.rs"),
                "fn main() { println!(\"cargo::rustc-cfg=extra\"); }\n",
            )
            .unwrap();
        }
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(plan(r, &b, &h).is_err(), "{label}: must fail closed");
    }

    // P1-5: nested module `src/parent/main.rs` declaring `mod child;` resolves
    // `src/parent/main/child.rs` and fails closed when it contains a test.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/parent/main")).unwrap();
        std::fs::write(
            r.join("src/parent/main/child.rs"),
            "#[test]\nfn added() {}\n",
        )
        .unwrap();
        std::fs::write(r.join("src/parent/main.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(r.join("src/parent/mod.rs"), "pub mod main;\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub mod parent;\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/parent/main.rs"),
            "mod child;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "nested src/parent/main.rs mod child; must resolve src/parent/main/child.rs"
        );
    }

    // P2-2: spliced negative tree following `include!("checks.inc")` containing
    // `mod child;` where `child.rs` is absent on base fails closed (E0583).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/checks.inc"), "mod child;\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/child.rs"), "pub fn c() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod checks { include!(\"checks.inc\"); #[test] fn ok() {} }\n",
        )
        .unwrap();
        let h = commit(r);
        let err = plan(r, &b, &h).err().expect(
            "include! edge in spliced negative tree leading to missing child.rs must fail closed",
        );
        assert!(err.to_string().contains("E0583"), "{err}");
    }
}

#[test]
fn round14_nested_macro_calls_scoped_reexports_build_inputs_and_utf8_escape() {
    // P1-1: `items! { mod cases; }` AND `items! { crate::gen_test!(); }` both fail closed.
    for head_lib in [
        "macro_rules! items { ($($t:tt)*) => { $($t)* }; }\nitems! { mod cases; }\npub fn prod() -> i32 { 2 }\n",
        "mod defs;\nmacro_rules! items { ($($t:tt)*) => { $($t)* }; }\nitems! { crate::gen_test!(); }\npub fn prod() -> i32 { 2 }\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "#[macro_export]\nmacro_rules! gen_test { () => { #[test] fn added() {} }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmacro_rules! items { ($($t:tt)*) => { $($t)* }; }\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), head_lib).unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "nested macro activation must fail closed: {head_lib}"
        );
    }

    // P1-2: changing `noop as make` -> `gen_test as make` fails closed even when:
    // (a) another module already exports a dangerous `make`,
    // (b) the unchanged caller lives inside `#[cfg(test)] mod checks`, AND
    // (c) the caller file also contains an unrelated `include!`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "#[macro_export]\nmacro_rules! noop { () => {}; }\n#[macro_export]\nmacro_rules! gen_test { () => { #[test] fn added() {} }; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/other.rs"), "pub use crate::gen_test as make;\n").unwrap();
        std::fs::write(r.join("src/alias.rs"), "pub use crate::noop as make;\n").unwrap();
        std::fs::write(r.join("src/empty.inc"), "// ok\n").unwrap();
        std::fs::write(
            r.join("src/caller.rs"),
            "include!(\"empty.inc\");\n#[cfg(test)]\nmod checks { crate::alias::make!(); }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub mod other;\npub mod alias;\nmod caller;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/alias.rs"), "pub use crate::gen_test as make;\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub mod other;\npub mod alias;\nmod caller;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "scoped re-export activating caller in #[cfg(test)] mod with include! must fail closed"
        );
    }

    // P1-3a: build script macro emitting `mod $m;` fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("build.rs"),
            "macro_rules! load { ($m:ident) => { mod $m; }; }\nload!(helper);\nfn main() { helper::run(); }\n",
        )
        .unwrap();
        std::fs::write(r.join("helper.rs"), "pub fn run() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("helper.rs"),
            "pub fn run() { println!(\"cargo::rustc-cfg=extra\"); }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "build.rs macro mod $m; must fail closed"
        );
    }

    // P1-3b: build script `include_str!("flag.txt")` reading modified `flag.txt` fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("build.rs"),
            "fn main() { if include_str!(\"flag.txt\").trim() == \"on\" { println!(\"cargo::rustc-cfg=extra\"); } }\n",
        )
        .unwrap();
        std::fs::write(r.join("flag.txt"), "off\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("flag.txt"), "on\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "modifying flag.txt read by build.rs include_str! must fail closed"
        );
    }

    // P1-3c: build script observing `env!("CARGO_PKG_VERSION")` fails closed on version bump.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            r.join("build.rs"),
            "fn main() { if env!(\"CARGO_PKG_VERSION\") == \"0.2.0\" { println!(\"cargo::rustc-cfg=extra\"); } }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "Cargo.toml version bump with build.rs must fail closed"
        );
    }

    // P2-1: spliced `include!(concat!("checks", ".inc"))` fails closed instead of producing E0583 tree.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/checks.inc"), "#[test]\nfn ok() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod checks { include!(concat!(\"checks\", \".inc\")); #[test] fn a() {} }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "spliced unresolved include!(concat!()) must fail closed"
        );
    }

    // P2-2: malformed `\x0é` escape in Cargo.toml returns Err (no UTF-8 slice panic).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\ndescription = \"\\x0\u{00e9}\"\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "malformed \\x0é escape must fail closed without panicking"
        );
    }
}

#[test]
fn round15_inline_mod_reexports_nested_attr_aliases_build_io_repetition_mod_symlinks_and_expr_include()
 {
    // P1-1: two inline modules in the SAME file both exporting `make`; one
    // already exports `gen_test as make`, the other switches `noop as make` ->
    // `gen_test as make` -> must still fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "#[macro_export]\nmacro_rules! noop { () => {}; }\n#[macro_export]\nmacro_rules! gen_test { () => { #[test] fn added() {} }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/aliases.rs"),
            "pub mod a { pub use crate::gen_test as make; }\npub mod b { pub use crate::noop as make; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/caller.rs"), "crate::aliases::b::make!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub mod aliases;\nmod caller;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/aliases.rs"),
            "pub mod a { pub use crate::gen_test as make; }\npub mod b { pub use crate::gen_test as make; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub mod aliases;\nmod caller;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "inline module re-export flip in same file must fail closed"
        );
    }

    // P1-2: `items! { #[crate::attrs::case] fn added() {} }` catches cross-file test alias.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/attrs.rs"),
            "pub use core::prelude::v1::test as case;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub mod attrs;\nmacro_rules! items { ($($t:tt)*) => { $($t)* }; }\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "pub mod attrs;\nmacro_rules! items { ($($t:tt)*) => { $($t)* }; }\nitems! { #[crate::attrs::case] fn added() {} }\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "cross-file test alias inside macro input must fail closed"
        );
    }

    // P1-3: build script with `matches!(include_str!("flag.txt")...)` OR
    // `std::fs::read_to_string("flag.txt")` fails closed when `flag.txt` changes.
    for build_src in [
        "fn main() { if matches!(include_str!(\"flag.txt\").trim(), \"on\") { println!(\"cargo::rustc-cfg=extra\"); } }\n",
        "fn main() { if std::fs::read_to_string(\"flag.txt\").unwrap().trim() == \"on\" { println!(\"cargo::rustc-cfg=extra\"); } }\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("build.rs"), build_src).unwrap();
        std::fs::write(r.join("flag.txt"), "off\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("flag.txt"), "on\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "build-script nested include_str! / fs::read_to_string must fail closed: {build_src}"
        );
    }

    // P1-4: `macro_rules! modules { ($($t:tt)*) => { mod $($t)*; }; }` + `modules!(cases);`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! modules { ($($t:tt)*) => { mod $($t)*; }; }\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! modules { ($($t:tt)*) => { mod $($t)*; }; }\nmodules!(cases);\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "macro repetition `mod $($t)*;` must fail closed"
        );
    }

    // P1-5: tracked git directory symlink `src/current -> real` with
    // `#[path = "current/cases.rs"] mod cases;` AND `include!("current/cases.inc")`.
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/real")).unwrap();
        std::os::unix::fs::symlink("real", r.join("src/current")).unwrap();
        std::fs::write(r.join("src/real/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"current/cases.rs\"]\nmod cases;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "#[path] through tracked git symlink must fail closed"
        );

        // Also test unchanged `include!("current/cases.inc")` targeting modified `.inc`.
        let dir2 = tempfile::tempdir().unwrap();
        let r2 = dir2.path();
        run(r2, &["init", "-q"]);
        std::fs::create_dir_all(r2.join("src/real")).unwrap();
        std::os::unix::fs::symlink("real", r2.join("src/current")).unwrap();
        std::fs::write(r2.join("src/real/cases.inc"), "pub fn h() {}\n").unwrap();
        std::fs::write(
            r2.join("src/lib.rs"),
            "include!(\"current/cases.inc\");\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b2 = commit(r2);
        std::fs::write(
            r2.join("src/real/cases.inc"),
            "pub fn h() { let _ = 1; }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h2 = commit(r2);
        assert!(
            plan(r2, &b2, &h2).unwrap().tree.is_some(),
            "include! through tracked git symlink must discover src/real/cases.inc"
        );
    }

    // P2: expression-position included fragment `{ include!(concat!("more", ".inc")) }`
    // fails closed during negative-tree traversal instead of emitting a broken tree.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/expr.inc"),
            "{ include!(concat!(\"more\", \".inc\")) }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/more.inc"), "42\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn ok() { let _: i32 = include!(\"expr.inc\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "expression-position include!(concat!()) inside included fragment must fail closed"
        );
    }
}

#[test]
fn round16_reexports_nested_attrs_macros_symlinks_and_build_directives() {
    // P1-1: same-name re-export swap (`defs::a::make` -> `defs::b::make`),
    // explicit `as make`, complementary `#[cfg]` swaps, AND chained alias
    // propagation (`mid::make` -> unchanged `top::build` -> unchanged caller).
    for (base_alias, head_alias, desc) in [
        (
            "pub use crate::defs::a::make;\n",
            "pub use crate::defs::b::make;\n",
            "same-name re-export swap",
        ),
        (
            "pub use crate::defs::a::make as make;\n",
            "pub use crate::defs::b::make as make;\n",
            "explicit `as make` swap",
        ),
        (
            "#[cfg(unix)]\npub use crate::defs::a::make;\n#[cfg(windows)]\npub use crate::defs::b::make;\n",
            "#[cfg(windows)]\npub use crate::defs::a::make;\n#[cfg(unix)]\npub use crate::defs::b::make;\n",
            "complementary #[cfg] swap",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "pub mod a { #[macro_export] macro_rules! noop_m { () => {}; } pub use noop_m as make; }\n\
             pub mod b { #[macro_export] macro_rules! gen_m { () => { #[test] fn added() {} }; } pub use gen_m as make; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/alias.rs"), base_alias).unwrap();
        std::fs::write(
            r.join("src/top.rs"),
            "pub use crate::alias::make as build;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod alias;\nmod top;\ntop::build!();\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/alias.rs"), head_alias).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod alias;\nmod top;\ntop::build!();\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1 ({desc}) must fail closed when activating unchanged caller"
        );
    }

    // P1-2: cross-file test alias named `inline` inside macro input AND
    // `$a:meta` macro invoked with `crate::attrs::case`.
    for (attrs_src, lib_base, lib_head, desc) in [
        (
            "pub use core::prelude::v1::test as inline;\n",
            "mod attrs;\nmacro_rules! items { ($($t:tt)*) => { $($t)* }; }\npub fn prod() -> i32 { 1 }\n",
            "mod attrs;\nmacro_rules! items { ($($t:tt)*) => { $($t)* }; }\nitems! { #[crate::attrs::inline] fn added() {} }\npub fn prod() -> i32 { 2 }\n",
            "builtin-named cross-file alias inside macro input",
        ),
        (
            "pub use core::prelude::v1::test as case;\n",
            "mod attrs;\nmacro_rules! m { ($a:meta) => { #[$a] fn added() {} }; }\npub fn prod() -> i32 { 1 }\n",
            "mod attrs;\nmacro_rules! m { ($a:meta) => { #[$a] fn added() {} }; }\nm!(crate::attrs::case);\npub fn prod() -> i32 { 2 }\n",
            "$a:meta macro with cross-file alias argument",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/attrs.rs"), attrs_src).unwrap();
        std::fs::write(r.join("src/lib.rs"), lib_base).unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), lib_head).unwrap();
        let h = commit(r);
        assert!(plan(r, &b, &h).is_err(), "P1-2 ({desc}) must fail closed");
    }

    // P1-3: macro repetition receiving `;` from invocation AND metavariable
    // emitting `mod` keyword.
    for (lib_base, lib_head, desc) in [
        (
            "macro_rules! m { ($($t:tt)*) => { mod $($t)* }; }\npub fn prod() -> i32 { 1 }\n",
            "macro_rules! m { ($($t:tt)*) => { mod $($t)* }; }\nm!(cases;);\npub fn prod() -> i32 { 2 }\n",
            "macro repetition receiving semicolon from invocation",
        ),
        (
            "macro_rules! m { ($kw:ident $n:ident) => { $kw $n; }; }\npub fn prod() -> i32 { 1 }\n",
            "macro_rules! m { ($kw:ident $n:ident) => { $kw $n; }; }\nm!(mod cases);\npub fn prod() -> i32 { 2 }\n",
            "metavariable emitting `mod` keyword",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), lib_base).unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), lib_head).unwrap();
        let h = commit(r);
        assert!(plan(r, &b, &h).is_err(), "P1-3 ({desc}) must fail closed");
    }

    // P1-4, P1-5, P2-1a: Unix symlink tests (retargeting, `current/../cases.rs`,
    // symlinked `src/lib.rs`, `build.rs`, `.cargo/config.toml`, and negative-tree
    // traversal of newly added symlink).
    #[cfg(unix)]
    {
        // P1-4a: retargeting `src/current` from safe dir to test dir.
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/safe")).unwrap();
        std::fs::create_dir_all(r.join("src/real")).unwrap();
        std::fs::write(r.join("src/safe/cases.rs"), "pub fn ok() {}\n").unwrap();
        std::fs::write(r.join("src/real/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::os::unix::fs::symlink("safe", r.join("src/current")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"current/cases.rs\"]\nmod cases;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::remove_file(r.join("src/current")).unwrap();
        std::os::unix::fs::symlink("real", r.join("src/current")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"current/cases.rs\"]\nmod cases;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4a: retargeting symlink to test-bearing directory must fail closed"
        );

        // P1-4b: `#[path = "current/../cases.rs"]` expands `src/current -> a/b`
        // BEFORE collapsing `..` to resolve `src/a/cases.rs`.
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/a/b")).unwrap();
        std::fs::write(r.join("src/a/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::os::unix::fs::symlink("a/b", r.join("src/current")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"current/../cases.rs\"]\nmod cases;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4b: symlink expansion before `..` must detect src/a/cases.rs"
        );

        // P1-5a: symlinked `src/lib.rs -> lib.inc`.
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(r.join("src/lib.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::os::unix::fs::symlink("lib.inc", r.join("src/lib.rs")).unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).unwrap().tree.is_some(),
            "P1-5a: symlinked src/lib.rs -> lib.inc must discover src/lib.inc"
        );

        // P1-5b: symlinked `build.rs -> scripts/build.inc`.
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("scripts")).unwrap();
        std::fs::write(r.join("scripts/build.inc"), "fn main() {}\n").unwrap();
        std::os::unix::fs::symlink("scripts/build.inc", r.join("build.rs")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("scripts/build.inc"),
            "fn main() { println!(\"cargo::rustc-cfg=extra\"); }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-5b: symlinked build.rs -> scripts/build.inc must fail closed when edited"
        );

        // P1-5c: symlinked `.cargo/config.toml -> ../cfg.inc`.
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join(".cargo")).unwrap();
        std::fs::write(r.join("cfg.inc"), "[build]\n").unwrap();
        std::os::unix::fs::symlink("../cfg.inc", r.join(".cargo/config.toml")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("cfg.inc"),
            "[build]\nrustflags = [\"--cfg\", \"extra\"]\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-5c: symlinked .cargo/config.toml -> ../cfg.inc must fail closed when edited"
        );

        // P2-1a: spliced negative tree traversing newly added symlink absent on base.
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/real")).unwrap();
        std::fs::write(r.join("src/real/helper.rs"), "pub fn h() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::os::unix::fs::symlink("real", r.join("src/link")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod checks {\n    #[path = \"link/helper.rs\"]\n    mod helper;\n    #[test]\n    fn ok() { helper::h(); }\n}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P2-1a: spliced negative tree traversing added symlink absent on base must fail closed"
        );
    }

    // P2-1b: expression fragment containing local `use std::include as load;`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/expr.inc"),
            "{ use std::include as load; load!(concat!(\"more\", \".inc\")) }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/more.inc"), "42\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn ok() { let _: i32 = include!(\"expr.inc\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P2-1b: expression fragment with local `use std::include as load;` must fail closed"
        );
    }

    // P2-2: unchanged `build.rs` with ONLY `println!("cargo::rerun-if-changed=build.rs");`
    // allows an unrelated production-only edit to return `tree: None`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("build.rs"),
            "fn main() {\n    println!(\"cargo::rerun-if-changed=build.rs\");\n}\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).expect("static rerun-if-changed build.rs must not block prod edit");
        assert!(
            p.tree.is_none(),
            "P2-2: unrelated prod-only edit with static rerun-if-changed build.rs needs no negative"
        );
    }
}

#[test]
fn round17_unrun_mod_symlink_logical_reexport_shadow_macro_nfc_config_include_and_dirs() {
    // P1-1: adding production `mod cases;` alongside an inline regression test
    // and a test inside existing unreferenced `src/cases.rs` must fail closed
    // so `src/cases.rs` cannot go unrun on base.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.rs"), "pub fn h() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.rs"),
            "pub fn h() {}\n#[test]\nfn unrun_on_base() {}\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod cases;\npub fn prod() -> i32 { 2 }\n#[test]\nfn reg() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1: adding production `mod cases;` pointing to test-bearing cases.rs alongside another test must fail closed"
        );
    }

    // P1-2: symlink `src/lib.rs -> ../real/root.inc` adding `mod cases;`
    // activates `src/cases.rs` via logical directory `src/`.
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("real")).unwrap();
        std::fs::write(r.join("real/root.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(r.join("src/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::os::unix::fs::symlink("../real/root.inc", r.join("src/lib.rs")).unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("real/root.inc"),
            "mod cases;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: mod cases; inside symlinked src/lib.rs -> ../real/root.inc must resolve src/cases.rs"
        );
    }

    // P1-3a: swapping module prefix `defs::a as chosen` -> `defs::b as chosen`
    // propagates through unchanged `pub use crate::alias::chosen::make as build;`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "pub mod a { #[macro_export] macro_rules! noop_m { () => {}; } pub use noop_m as make; }\n\
             pub mod b { #[macro_export] macro_rules! gen_m { () => { #[test] fn added() {} }; } pub use gen_m as make; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/alias.rs"),
            "pub use crate::defs::a as chosen;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/top.rs"),
            "pub use crate::alias::chosen::make as build;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod alias;\nmod top;\ntop::build!();\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/alias.rs"),
            "pub use crate::defs::b as chosen;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod alias;\nmod top;\ntop::build!();\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3a: module prefix swap through `chosen::make as build` must fail closed"
        );
    }

    // P1-3b: removing an explicit shadowing no-op import exposes a glob-imported
    // test generator.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "pub mod a { #[macro_export] macro_rules! noop_m { () => {}; } pub use noop_m as make; }\n\
             pub mod b { #[macro_export] macro_rules! gen_m { () => { #[test] fn added() {} }; } pub use gen_m as make; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/alias.rs"),
            "pub use crate::defs::b::*;\npub use crate::defs::a::make;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod alias;\nalias::make!();\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/alias.rs"), "pub use crate::defs::b::*;\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod alias;\nalias::make!();\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3b: deleting explicit shadowing import over glob-imported test generator must fail closed"
        );
    }

    // P1-4: nested macro forwarding `macro_rules! outer { () => { inner!(mod cases); }; }`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! inner { ($kw:ident $n:ident) => { $kw $n; }; }\n\
             macro_rules! outer { () => { inner!(mod cases); }; }\n\
             pub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! inner { ($kw:ident $n:ident) => { $kw $n; }; }\n\
             macro_rules! outer { () => { inner!(mod cases); }; }\n\
             outer!();\n\
             pub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4: nested macro forwarding `inner!(mod cases)` must fail closed"
        );
    }

    // P1-5: Unicode NFC-equivalent attribute alias (`café` vs `cafe\u{301}`).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/attrs.rs"),
            "pub use core::prelude::v1::test as caf\u{00e9};\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod attrs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod attrs;\npub fn prod() -> i32 { 2 }\n#[attrs::cafe\u{0301}]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-5: NFC-equivalent non-ASCII attribute alias must fail closed"
        );
    }

    // P1-6: `.cargo/config.toml` `include = ["flags.toml"]` guards `.cargo/flags.toml`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join(".cargo")).unwrap();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(r.join(".cargo/config.toml"), "include = [\"flags.toml\"]\n").unwrap();
        std::fs::write(r.join(".cargo/flags.toml"), "[build]\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 1 }\n#[cfg(extra)]\n#[test]\nfn dormant() {}\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join(".cargo/flags.toml"),
            "[build]\nrustflags = [\"--cfg\", \"extra\"]\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(extra)]\n#[test]\nfn dormant() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-6: editing file included via `.cargo/config.toml` `include = [...]` must fail closed"
        );
    }

    // P2-1: negative tree traversing newly added intermediate directory
    // `newdir/../helper.rs` absent on base fails closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(r.join("src/helper.rs"), "pub fn h() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::create_dir_all(r.join("src/newdir")).unwrap();
        std::fs::write(r.join("src/newdir/keep.txt"), "x\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod checks {\n    #[path = \"newdir/../helper.rs\"]\n    mod helper;\n    #[test]\n    fn ok() { helper::h(); }\n}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P2-1: negative tree traversing newdir/.. absent on base must fail closed"
        );
    }

    // P2-2: unchanged `#[cfg(any())] include!("./build.rs");` terminates promptly.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("build.rs"),
            "#[cfg(any())]\ninclude!(\"./build.rs\");\nfn main() {}\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).expect("self-include `./build.rs` must terminate promptly");
        assert!(p.tree.is_none());
    }
}

#[test]
fn round18_repath_deletion_cargo_with_negative_added_root_kelvin_glob_wrapper_and_symlink_neg() {
    // P1-2: changing `#[path="old.rs"] mod cases;` to `#[path="tests/new.rs"]`
    // while deleting an UNRELATED `src/tests/spare.rs` and adding a failing
    // inline regression must fail closed (not be exempted as a moved test).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/tests")).unwrap();
        std::fs::write(r.join("src/old.rs"), "pub fn h() {}\n").unwrap();
        std::fs::write(r.join("src/tests/spare.rs"), "#[test]\nfn spare() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"old.rs\"]\nmod cases;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::remove_file(r.join("src/tests/spare.rs")).unwrap();
        std::fs::write(r.join("src/tests/new.rs"), "#[test]\nfn unrun() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"tests/new.rs\"]\nmod cases;\npub fn prod() -> i32 { 2 }\n#[test]\nfn reg() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: unrelated test deletion must not exempt repath to newly activated test file"
        );
    }

    // P1-3: enabling `#[cfg(extra)] #[test]` via `.cargo/flags.toml` alongside
    // a new inline regression test must still fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join(".cargo")).unwrap();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(r.join(".cargo/config.toml"), "include = [\"flags.toml\"]\n").unwrap();
        std::fs::write(r.join(".cargo/flags.toml"), "[build]\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 1 }\n#[cfg(extra)]\n#[test]\nfn dormant() {}\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join(".cargo/flags.toml"),
            "[build]\nrustflags = [\"--cfg\", \"extra\"]\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(extra)]\n#[test]\nfn dormant() {}\n#[test]\nfn reg() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3: Cargo config activation alongside another regression test must fail closed"
        );
    }

    // P1-4: newly added `src/main.rs` with `#[cfg(test)] mod cases;` alongside
    // an inline regression in `src/lib.rs` must fail closed because `src/main.rs`
    // is NOT spliced onto base.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.rs"), "#[test]\nfn pre_existing() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/main.rs"),
            "#[cfg(test)]\nmod cases;\nfn main() {}\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn reg() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4: #[cfg(test)] mod cases; in newly added src/main.rs must fail closed"
        );
    }

    // P1-5: Kelvin sign `K` (U+212A -> ASCII `K`) in both attribute alias
    // (`#[attrs::K]`) and external module (`mod K;` -> `src/K.rs`).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/attrs.rs"),
            "pub use core::prelude::v1::test as K;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod attrs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod attrs;\npub fn prod() -> i32 { 2 }\n#[attrs::\u{212A}]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-5a: Kelvin sign U+212A attribute matching ASCII alias K must fail closed"
        );

        let dir2 = tempfile::tempdir().unwrap();
        let r2 = dir2.path();
        run(r2, &["init", "-q"]);
        std::fs::create_dir(r2.join("src")).unwrap();
        std::fs::write(r2.join("src/K.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(r2.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b2 = commit(r2);
        std::fs::write(
            r2.join("src/lib.rs"),
            "mod \u{212A};\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h2 = commit(r2);
        assert!(
            plan(r2, &b2, &h2).is_err(),
            "P1-5b: mod U+212A activating src/K.rs must fail closed"
        );
    }

    // P1-6: glob re-export wrapper modules (`mod b { pub use super::yes::*; }`)
    // propagate into `dangerous_modules` when swapped via `pub use defs::b as chosen;`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "pub mod no { #[macro_export] macro_rules! noop_m { () => {}; } pub use noop_m as make; }\n\
             pub mod yes { #[macro_export] macro_rules! gen_m { () => { #[test] fn added() {} }; } pub use gen_m as make; }\n\
             pub mod a { pub use super::no::*; }\n\
             pub mod b { pub use super::yes::*; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/alias.rs"),
            "pub use crate::defs::a as chosen;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod alias;\nalias::chosen::make!();\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/alias.rs"),
            "pub use crate::defs::b as chosen;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod alias;\nalias::chosen::make!();\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-6: glob re-export wrapper swap must fail closed"
        );
    }

    // P1-7: nested macro forwarding `outer!()` -> `inner!(mod cases {})`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.rs"), "#[test]\nfn added() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! inner { ($kw:ident $n:ident {}) => { $kw $n; }; }\n\
             macro_rules! outer { () => { inner!(mod cases {}); }; }\n\
             pub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! inner { ($kw:ident $n:ident {}) => { $kw $n; }; }\n\
             macro_rules! outer { () => { inner!(mod cases {}); }; }\n\
             outer!();\n\
             pub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-7: nested macro forwarding `inner!(mod cases {{}})` must fail closed"
        );
    }

    // P2-8: negative-tree traversal preserves `(logical, target)` for symlinked
    // `src/cases.rs -> ../real/cases.inc` including newly added `src/helper.inc`.
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("real")).unwrap();
        std::fs::write(
            r.join("real/cases.inc"),
            "include!(\"helper.inc\");\n#[test]\nfn ok() {}\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("../real/cases.inc", r.join("src/cases.rs")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/helper.inc"), "pub fn h() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod cases;\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P2-8: symlinked mod target including newly added logical-dir helper.inc must fail closed"
        );
    }
}

#[test]
fn round19_ambiguous_repath_enclosing_path_mod_repath_macro_non_ascii_ancestor_and_copied_symlink()
{
    // P1-1: deleting decoy `src/lib/tests/old.rs` while actual `src/tests/old.rs`
    // remains must NOT exempt repathing `#[path = "tests/old.rs"] mod cases;` to
    // `#[path = "tests/new.rs"] mod cases;`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/lib/tests")).unwrap();
        std::fs::create_dir_all(r.join("src/tests")).unwrap();
        std::fs::write(r.join("src/lib/tests/old.rs"), "#[test]\nfn decoy() {}\n").unwrap();
        std::fs::write(r.join("src/tests/old.rs"), "pub fn real_old() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"tests/old.rs\"]\nmod cases;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::remove_file(r.join("src/lib/tests/old.rs")).unwrap();
        std::fs::write(r.join("src/tests/new.rs"), "#[test]\nfn unrun() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"tests/new.rs\"]\nmod cases;\npub fn prod() -> i32 { 2 }\n#[test]\nfn reg() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1: decoy deletion must not exempt ambiguous old-target repath"
        );
    }

    // P1-2: changing enclosing `#[path = "a"] mod holder { #[cfg(test)] mod cases; }`
    // to `#[path = "b"]` alongside an inline regression must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/a")).unwrap();
        std::fs::create_dir_all(r.join("src/b")).unwrap();
        std::fs::write(r.join("src/a/cases.rs"), "#[test]\nfn old_case() {}\n").unwrap();
        std::fs::write(r.join("src/b/cases.rs"), "#[test]\nfn new_case() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"a\"]\nmod holder {\n    #[cfg(test)]\n    mod cases;\n}\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"b\"]\nmod holder {\n    #[cfg(test)]\n    mod cases;\n}\npub fn prod() -> i32 { 2 }\n#[test]\nfn reg() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: changed enclosing #[path] on module holding #[cfg(test)] mod must fail closed"
        );
    }

    // P1-3: repathing `#[path = "noop.rs"] mod defs;` -> `#[path = "gen.rs"] mod defs;`
    // activates unchanged `crate::defs::make!()` caller in `client.rs`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/noop.rs"),
            "#[macro_export]\nmacro_rules! noop_m { () => {}; }\npub use noop_m as make;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/gen.rs"),
            "#[macro_export]\nmacro_rules! gen_m { () => { #[test] fn newtest() {} }; }\npub use gen_m as make;\n",
        )
        .unwrap();
        std::fs::write(r.join("src/client.rs"), "crate::defs::make!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"noop.rs\"]\nmod defs;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"gen.rs\"]\nmod defs;\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3: repathing mod defs from noop.rs to gen.rs must fail closed"
        );
    }

    // P1-4: non-ASCII decomposed ancestor `mod cafe\u{0301} { mod cases; }`
    // activating existing precomposed `src/café/cases.rs`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/caf\u{00e9}")).unwrap();
        std::fs::write(
            r.join("src/caf\u{00e9}/cases.rs"),
            "#[test]\nfn newtest() {}\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod cafe\u{0301} {\n    mod cases;\n}\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4: decomposed non-ASCII ancestor module must fail closed against precomposed path"
        );
    }

    // P2-5: copied test root `tests/suite.inc` reached through unchanged
    // symlink `src/cases.rs -> ../tests/suite.inc` including newly added `src/helper.inc`.
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("tests")).unwrap();
        std::fs::write(r.join("tests/suite.inc"), "#[test]\nfn old() {}\n").unwrap();
        std::os::unix::fs::symlink("../tests/suite.inc", r.join("src/cases.rs")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg(test)]\nmod cases;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/helper.inc"), "pub fn h() {}\n").unwrap();
        std::fs::write(
            r.join("tests/suite.inc"),
            "include!(\"helper.inc\");\n#[test]\nfn new() { h(); }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg(test)]\nmod cases;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P2-5: copied test root reached via symlink must check logical-dir include!"
        );
    }
}

#[test]
fn round20_path_removal_globs_macro_use_order_nfc_neg_symlink_root_and_include_str() {
    // P1-1: removing `#[path = "noop.rs"]` on `mod defs;` activates default
    // `src/defs.rs` which ONLY re-exports an existing generator (no inline
    // `macro_rules!` inside `src/defs.rs`, exercising structural binding diff).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/generators.rs"),
            "#[macro_export]\nmacro_rules! noop_m { () => {}; }\n#[macro_export]\nmacro_rules! gen_m { () => { #[test] fn newtest() {} }; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/noop.rs"), "pub use crate::noop_m as make;\n").unwrap();
        std::fs::write(r.join("src/defs.rs"), "pub use crate::gen_m as make;\n").unwrap();
        std::fs::write(r.join("src/client.rs"), "crate::defs::make!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod generators;\n#[path = \"noop.rs\"]\nmod defs;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod generators;\nmod defs;\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1: removing #[path] to activate default defs.rs re-exporting test generator must fail closed"
        );
    }

    // P1-2: activated file using `pub(crate) use crate::generators::*;` AND
    // unchanged caller using `use crate::defs::*; make!();`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/generators.rs"),
            "#[macro_export]\nmacro_rules! gen_m { () => { #[test] fn newtest() {} }; }\npub use gen_m as make;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/noop.rs"),
            "#[macro_export]\nmacro_rules! noop_m { () => {}; }\npub use noop_m as make;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/gen.rs"),
            "pub(crate) use crate::generators::*;\n",
        )
        .unwrap();
        std::fs::write(r.join("src/client.rs"), "use crate::defs::*;\nmake!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod generators;\n#[path = \"noop.rs\"]\nmod defs;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod generators;\n#[path = \"gen.rs\"]\nmod defs;\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: glob re-export in activated file + glob import in caller must fail closed"
        );
    }

    // P1-3: reordering `#[macro_use]` modules OR removing `#[macro_use]` from
    // shadowing noop module activates generator in unchanged `client.rs`.
    for (head_lib, desc) in [
        (
            "#[macro_use]\nmod noop;\n#[macro_use]\nmod gen;\nmod client;\npub fn prod() -> i32 { 2 }\n",
            "reordering #[macro_use] modules",
        ),
        (
            "#[macro_use]\nmod gen;\nmod noop;\nmod client;\npub fn prod() -> i32 { 2 }\n",
            "removing #[macro_use] from shadowing noop module",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/gen.rs"),
            "macro_rules! make { () => { #[test] fn newtest() {} }; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/noop.rs"), "macro_rules! make { () => {}; }\n").unwrap();
        std::fs::write(r.join("src/client.rs"), "make!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[macro_use]\nmod gen;\n#[macro_use]\nmod noop;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), head_lib).unwrap();
        let h = commit(r);
        assert!(plan(r, &b, &h).is_err(), "P1-3 ({desc}) must fail closed");
    }

    // P2-4: spliced `#[cfg(test)] mod cafe\u{0301} { mod cases; ... }` against
    // newly added `src/café/cases.rs` must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::create_dir_all(r.join("src/caf\u{00e9}")).unwrap();
        std::fs::write(r.join("src/caf\u{00e9}/cases.rs"), "pub fn h() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod cafe\u{0301} {\n    mod cases;\n    #[test]\n    fn ok() { cases::h(); }\n}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P2-4: spliced non-ASCII mod referencing added precomposed file must fail closed"
        );
    }

    // P2-5: replacing `tests/cases.rs` with symlink `../src/suite.rs` where
    // `src/suite.rs` declares `mod helper;` referencing newly added `src/helper.rs`.
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("tests")).unwrap();
        std::fs::write(r.join("src/suite.rs"), "mod helper;\n#[test]\nfn ok() {}\n").unwrap();
        std::fs::write(r.join("tests/cases.rs"), "#[test]\nfn old() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::remove_file(r.join("tests/cases.rs")).unwrap();
        std::os::unix::fs::symlink("../src/suite.rs", r.join("tests/cases.rs")).unwrap();
        std::fs::write(r.join("src/helper.rs"), "pub fn h() {}\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P2-5: symlinked copied test root referencing newly added helper must fail closed"
        );
    }

    // P2-6: added inline test using `include_str!("data.txt")` referencing newly
    // added `src/data.txt` absent on base must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/data.txt"), "hello\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn ok() { let _ = include_str!(\"data.txt\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P2-6: test include_str! referencing newly added non-test fixture must fail closed"
        );
    }
}

#[test]
fn round21_structural_binding_diff_cross_file_fixture_alias_and_non_rs_symlink_test_root() {
    // P1-1: moving local shadowing `macro_rules! make` from before `mod client;`
    // to after `mod client;` activates `#[macro_use] mod generators;` in `client.rs`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/generators.rs"),
            "macro_rules! make { () => { #[test] fn newtest() {} }; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/client.rs"), "make!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[macro_use]\nmod generators;\nmacro_rules! make { () => {}; }\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[macro_use]\nmod generators;\nmod client;\nmacro_rules! make { () => {}; }\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1: moving local shadowing macro_rules! past mod client must fail closed"
        );
    }

    // P1-2: repathing shadowing `#[macro_use] #[path="noop.rs"] mod shadow;` to `empty.rs`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/generators.rs"),
            "macro_rules! make { () => { #[test] fn newtest() {} }; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/noop.rs"), "macro_rules! make { () => {}; }\n").unwrap();
        std::fs::write(r.join("src/empty.rs"), "\n").unwrap();
        std::fs::write(r.join("src/client.rs"), "make!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[macro_use]\nmod generators;\n#[macro_use]\n#[path = \"noop.rs\"]\nmod shadow;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[macro_use]\nmod generators;\n#[macro_use]\n#[path = \"empty.rs\"]\nmod shadow;\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: repathing shadowing #[macro_use] module to empty.rs must fail closed"
        );
    }

    // P1-3: `#[path = "real.rs"] mod generators;` + `pub(crate) use crate::generators::*;`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/real.rs"),
            "#[macro_export]\nmacro_rules! gen_m { () => { #[test] fn newtest() {} }; }\npub use gen_m as make;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/noop.rs"),
            "#[macro_export]\nmacro_rules! noop_m { () => {}; }\npub use noop_m as make;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/gen.rs"),
            "pub(crate) use crate::generators::*;\n",
        )
        .unwrap();
        std::fs::write(r.join("src/client.rs"), "use crate::defs::*;\nmake!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"real.rs\"]\nmod generators;\n#[path = \"noop.rs\"]\nmod defs;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[path = \"real.rs\"]\nmod generators;\n#[path = \"gen.rs\"]\nmod defs;\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3: renamed #[path] generator module behind glob re-export must fail closed"
        );
    }

    // P1-4: removing `#[path = "noop"]` from enclosing `mod outer { pub(crate) mod defs; }`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/noop")).unwrap();
        std::fs::create_dir_all(r.join("src/outer")).unwrap();
        std::fs::write(
            r.join("src/generators.rs"),
            "#[macro_export]\nmacro_rules! noop_m { () => {}; }\n#[macro_export]\nmacro_rules! gen_m { () => { #[test] fn newtest() {} }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/noop/defs.rs"),
            "pub use crate::noop_m as make;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/outer/defs.rs"),
            "pub use crate::gen_m as make;\n",
        )
        .unwrap();
        std::fs::write(r.join("src/client.rs"), "crate::outer::defs::make!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod generators;\n#[path = \"noop\"]\nmod outer {\n    pub(crate) mod defs;\n}\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod generators;\nmod outer {\n    pub(crate) mod defs;\n}\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4: removing enclosing inline mod #[path] activating generator must fail closed"
        );
    }

    // Control: pure function-body production edit in a repo with a test-gen
    // macro and unchanged binding structure still returns `tree: None`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/generators.rs"),
            "macro_rules! make { () => { #[test] fn newtest() {} }; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/client.rs"), "make!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[macro_use]\nmod generators;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[macro_use]\nmod generators;\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        let p =
            plan(r, &b, &h).expect("pure prod body edit with unchanged binding structure passes");
        assert!(p.tree.is_none());
    }

    // P2-5: cross-file `pub use std::include_str as fixture;` in new inline test.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/aliases.rs"),
            "pub use std::include_str as fixture;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod aliases;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/data.txt"), "hello\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod aliases;\npub fn prod() -> i32 { 2 }\n#[test]\nfn ok() { let _ = crate::aliases::fixture!(\"data.txt\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P2-5: cross-file include_str alias referencing added fixture must fail closed"
        );
    }

    // P2-6: non-`.rs` copied test root `tests/suite.inc` replaced with symlink
    // `../src/suite.rs` referencing newly added fixture `src/data.txt`.
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("tests")).unwrap();
        std::fs::write(
            r.join("src/suite.rs"),
            "#[test]\nfn ok() { let _ = include_str!(\"data.txt\"); }\n",
        )
        .unwrap();
        std::fs::write(r.join("tests/suite.inc"), "#[test]\nfn old() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg(test)]\n#[path = \"../tests/suite.inc\"]\nmod suite;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::remove_file(r.join("tests/suite.inc")).unwrap();
        std::os::unix::fs::symlink("../src/suite.rs", r.join("tests/suite.inc")).unwrap();
        std::fs::write(r.join("src/data.txt"), "hello\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg(test)]\n#[path = \"../tests/suite.inc\"]\nmod suite;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P2-6: non-.rs symlinked copied test root referencing added fixture must fail closed"
        );
    }
}

#[test]
fn round22_macro_wrapper_arms_macro_reexports_fixture_wrappers_and_empty_structural_sig() {
    // P1-1a: changing macro wrapper argument `$crate::cases!(off)` -> `$crate::cases!(on)`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/cases.rs"),
            "#[macro_export]\nmacro_rules! cases { (off) => {}; (on) => { #[test] fn newtest() {} }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/wrap.rs"),
            "#[macro_export]\nmacro_rules! run_cases { () => { $crate::cases!(off); }; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/client.rs"), "crate::run_cases!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod cases;\nmod wrap;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/wrap.rs"),
            "#[macro_export]\nmacro_rules! run_cases { () => { $crate::cases!(on); }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod cases;\nmod wrap;\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1a: changing macro wrapper arm argument off -> on must fail closed"
        );
    }

    // P1-1b: changing `a::make!()` -> `b::make!()` inside macro wrapper.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "pub mod a { #[macro_export] macro_rules! noop_m { () => {}; } pub use noop_m as make; }\n\
             pub mod b { #[macro_export] macro_rules! gen_m { () => { #[test] fn newtest() {} }; } pub use gen_m as make; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/wrap.rs"),
            "#[macro_export]\nmacro_rules! run_it { () => { $crate::defs::a::make!(); }; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/client.rs"), "crate::run_it!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod wrap;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/wrap.rs"),
            "#[macro_export]\nmacro_rules! run_it { () => { $crate::defs::b::make!(); }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod wrap;\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1b: changing a::make!() -> b::make!() inside macro wrapper must fail closed"
        );
    }

    // P1-2: macro-generated re-export `bind!(noop)` -> `bind!(gen_m)`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/generators.rs"),
            "#[macro_export]\nmacro_rules! noop { () => {}; }\n#[macro_export]\nmacro_rules! gen_m { () => { #[test] fn newtest() {} }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($m:ident) => { pub use crate::$m as make; }; }\nbind!(noop);\n",
        )
        .unwrap();
        std::fs::write(r.join("src/client.rs"), "crate::defs::make!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod generators;\nmod defs;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($m:ident) => { pub use crate::$m as make; }; }\nbind!(gen_m);\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod generators;\nmod defs;\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: macro-generated re-export bind!(noop) -> bind!(gen_m) must fail closed"
        );
    }

    // P2-3: fixture wrapper macro `fixture!("a.txt")` expanding to
    // `include_str!(concat!("data/", $f))` must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/data")).unwrap();
        std::fs::write(
            r.join("src/fixtures.rs"),
            "#[macro_export]\nmacro_rules! fixture { ($f:expr) => { include_str!(concat!(\"data/\", $f)) }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod fixtures;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/data/a.txt"), "hello\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod fixtures;\npub fn prod() -> i32 { 2 }\n#[test]\nfn ok() { let _ = crate::fixture!(\"a.txt\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P2-3: fixture wrapper transforming path via concat! must fail closed"
        );
    }

    // P2-4: adding an unrelated dedicated integration test (with no structural
    // items) alongside a production-body edit in a repo with an unchanged active
    // test generator succeeds and plans the negative tree.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("tests")).unwrap();
        std::fs::write(
            r.join("src/generators.rs"),
            "macro_rules! make { () => { #[test] fn existing() {} }; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/client.rs"), "make!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[macro_use]\nmod generators;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("tests/integration.rs"),
            "#[test]\nfn check_prod() { assert_eq!(2, 2); }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[macro_use]\nmod generators;\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).expect(
            "P2-4: adding dedicated integration test alongside prod body edit must succeed",
        );
        assert!(p.tree.is_some());
    }
}

#[test]
fn round23_macro_synthesized_aliases_cross_file_gen_body_and_subdir_plan() {
    // P1-1a: unchanged `bind!(test)` expanding to `pub use std::prelude::v1::$m as case;`
    // with new `#[crate::defs::case] fn added() {}`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($m:ident) => { pub use std::prelude::v1::$m as case; }; }\nbind!(test);\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1a: macro-synthesized `test as case` alias must fail closed"
        );
    }

    // P1-1b: dynamic `test as $alias` macro with new `#[crate::defs::case]`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($a:ident) => { pub use std::prelude::v1::test as $a; }; }\nbind!(case);\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1b: dynamic `test as $alias` macro must fail closed"
        );
    }

    // P1-2: exported macro emitting `#[crate::defs::case]` gaining a second test
    // while its caller stays unchanged.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "pub use std::prelude::v1::test as case;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/gen.rs"),
            "#[macro_export]\nmacro_rules! emit { () => { #[crate::defs::case] fn old() {} }; }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/client.rs"), "crate::emit!();\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod gen;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/gen.rs"),
            "#[macro_export]\nmacro_rules! emit { () => { #[crate::defs::case] fn old() {} #[crate::defs::case] fn new_one() {} }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod gen;\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: editing macro body emitting cross-file test alias must fail closed"
        );
    }

    // P1-3: unchanged `bind!(include)` -> `pub use std::$m as load;` discovering `cases.inc`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($m:ident) => { pub use std::$m as load; }; }\nbind!(include);\n",
        )
        .unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn h() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\ncrate::defs::load!(\"cases.inc\");\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn h() {}\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\ncrate::defs::load!(\"cases.inc\");\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        let res = plan(r, &b, &h);
        assert!(
            matches!(res, Err(_) | Ok(Plan { tree: Some(_), .. })),
            "P1-3: macro-synthesized include alias must never return tree: None"
        );
    }

    // P1-4: planning from a subdirectory (`src/`) must match planning from root.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn h() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "include!(\"cases.inc\");\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn h() {}\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "include!(\"cases.inc\");\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        let from_root = plan(r, &b, &h).unwrap();
        let from_subdir = plan(&r.join("src"), &b, &h).unwrap();
        assert!(from_root.tree.is_some());
        assert_eq!(
            from_root.tree, from_subdir.tree,
            "P1-4: planning from src/ subdirectory must produce identical negative tree"
        );
    }

    // P2-5: unchanged `bind!(include_str)` -> `pub use std::$m as fixture;` with
    // newly added `src/a.txt` absent on base must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($m:ident) => { pub use std::$m as fixture; }; }\nbind!(include_str);\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/a.txt"), "hello\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[test]\nfn ok() { let _ = crate::defs::fixture!(\"a.txt\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P2-5: macro-synthesized include_str alias referencing added fixture must fail closed"
        );
    }
}

#[test]
fn round24_forwarded_imports_item_emit_casts_and_trailing_space_repo() {
    // P1-1a: `macro_rules! bind { ($($p:tt)*) => { pub use $($p)*; }; }`
    // forwarding `std::prelude::v1::test as case` must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($($p:tt)*) => { pub use $($p)*; }; }\nbind!(std::prelude::v1::test as case);\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1a: forwarded `test as case` import must fail closed"
        );
    }

    // P1-1b: `bind!(std::include as load)` + edited `.inc` file with `#[test]`
    // must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($($p:tt)*) => { pub use $($p)*; }; }\nbind!(std::include as load);\n",
        )
        .unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\ncrate::defs::load!(\"cases.inc\");\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1b: forwarded `include as load` with edited `.inc` must fail closed"
        );
    }

    // P1-1c: `bind!(std::include_str as fixture)` + new inline test referencing
    // added fixture file must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($($p:tt)*) => { pub use $($p)*; }; }\nbind!(std::include_str as fixture);\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/a.txt"), "hello\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[test]\nfn added() { let _ = crate::defs::fixture!(\"a.txt\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1c: forwarded `include_str as fixture` with added fixture must fail closed"
        );
    }

    // P1-1d: generic passthrough macro forwarding `pub use ... as case;` must
    // also register the rename and fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! pass { ($($t:tt)*) => { $($t)* }; }\npass! { pub use std::prelude::v1::test as case; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1d: passthrough macro forwarding `pub use ... as case;` must fail closed"
        );
    }

    // P1-2a: changing an exported item-forwarding macro from discarding to
    // emitting activates an unchanged `crate::emit! { #[test] fn added() {} }`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "#[macro_export]\nmacro_rules! emit { ($i:item) => {}; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/client.rs"),
            "crate::emit! { #[test] fn added() {} }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            "#[macro_export]\nmacro_rules! emit { ($i:item) => { $i }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2a: changing discard macro to emit `$i` with unchanged `#[test]` caller must fail closed"
        );
    }

    // P1-2b: renamed caller `use crate::emit as run; run! { #[test] fn added() {} }`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "#[macro_export]\nmacro_rules! emit { ($i:item) => {}; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/client.rs"),
            "use crate::emit as run;\nrun! { #[test] fn added() {} }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod client;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            "#[macro_export]\nmacro_rules! emit { ($i:item) => { $i }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\nmod client;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2b: renamed item-forwarding macro caller must fail closed when macro body changes"
        );
    }

    // P2-1: ordinary expression casts (`((x) & 0x1f) as usize` and `$x as $ty`)
    // inside `macro_rules!` must NOT be misclassified as dynamic imports or
    // wildcard aliases (nor taint `usize` in `thread_local!`).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("tests")).unwrap();
        std::fs::write(
            r.join("src/id.rs"),
            "macro_rules! cast_helpers {\n    ($x:expr, $t:ty) => {{\n        let a = (($x) & 0x1f) as usize;\n        let b = ($x as $t) as usize;\n        a + b\n    }};\n}\npub fn val() -> usize { cast_helpers!(3u32, u64) }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/git.rs"),
            "thread_local! { static COUNT: usize = 0; }\npub fn prod() -> usize { COUNT.with(|c| *c) + 1 }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub mod git;\npub mod id;\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/git.rs"),
            "use std::cell::Cell;\nthread_local! { static COUNT: Cell<usize> = const { Cell::new(0) }; }\npub fn prod() -> usize { COUNT.with(|c| c.get()) + 2 }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("tests/smoke.rs"),
            "#[test]\nfn checks_prod() { assert_eq!(2, 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).expect(
            "P2-1: ordinary casts inside macro_rules! must not block unrelated negative runs",
        );
        assert!(p.tree.is_some());
        assert_eq!(p.tests, vec!["tests/smoke.rs"]);
    }

    // P2-2: repository checkout whose root directory name ends with a trailing
    // space must plan cleanly from a subdirectory without corrupting the path.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path().join("my repo ");
        std::fs::create_dir_all(r.join("src")).unwrap();
        run(&r, &["init", "-q"]);
        std::fs::write(r.join("src/cases.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "include!(\"cases.inc\");\n").unwrap();
        let b = commit(&r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(&r);
        let root_plan = plan(&r, &b, &h).unwrap();
        let sub_plan = plan(&r.join("src"), &b, &h)
            .expect("P2-2: planning from subdirectory inside trailing-space repo must succeed");
        assert!(sub_plan.tree.is_some());
        assert_eq!(sub_plan.tree, root_plan.tree);
        assert_eq!(sub_plan.tests, root_plan.tests);
    }
}

#[test]
fn round25_split_imports_macro_sources_and_ordinary_macro_args() {
    // P1-1a: split import where `use` is in the invocation (`bind!(use ...)`)
    // and `as case;` is in the macro definition (`pub $($p)* as case;`).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($($p:tt)*) => { pub $($p)* as case; }; }\nbind!(use std::prelude::v1::test);\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1a: split import `bind!(use ...)` + `pub $($p)* as case;` must fail closed"
        );
    }

    // P1-1b: split import where invocation carries `;` (`bind!(use std::prelude::v1::test;);`)
    // and macro strips `;` and emits `$u $p as case;`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($u:ident $p:path ;) => { pub $u $p as case; }; }\nbind!(use std::prelude::v1::test;);\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1b: split import with `;` in invocation + `as` in macro expansion must fail closed"
        );
    }

    // P1-2a: macro-generated `#[path = "cases.inc"] mod $name;` must treat
    // non-`.rs` edits as unresolved source dependencies.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! m { ($name:ident) => { #[path = \"cases.inc\"] mod $name; }; }\nm!(cases);\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2a: macro-generated `#[path = \"cases.inc\"] mod $name;` must fail closed on `.inc` edit"
        );
    }

    // P1-2b: indirect `$name!("cases.inc")` dispatch (`m!(include);`) must treat
    // non-`.rs` edits as unresolved source dependencies.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! m { ($name:ident) => { $name!(\"cases.inc\"); }; }\nm!(include);\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2b: indirect `$name!(\"cases.inc\")` macro dispatch must fail closed on `.inc` edit"
        );
    }

    // P2-1: ordinary identifier macro argument `getter!(path)` must NOT mark
    // `getter` as test-generating or reject an unrelated module's import +
    // production edit + inline test.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/getters.rs"),
            "macro_rules! getter { ($name:ident) => { pub fn $name() -> i32 { 1 } }; }\ngetter!(path);\n",
        )
        .unwrap();
        std::fs::write(r.join("src/other.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub mod getters;\npub mod other;\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/other.rs"),
            "use std::fmt;\npub fn prod() -> i32 { let _ = fmt::Error; 2 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn checks_prod() { assert_eq!(super::prod(), 2); }\n}\n",
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).expect(
            "P2-1: `getter!(path)` must not reject unrelated module changes with inline tests",
        );
        assert!(p.tree.is_some());
        assert_eq!(p.tests, vec!["src/other.rs"]);
    }
}

#[test]
fn round26_repeated_macro_paths_split_as_attr_tt_and_with_count_cast() {
    // P1-1: separated repetition macro path `$($p)::*!("cases.inc")` with
    // `m!(std::include)` must fail closed when `cases.inc` is edited.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! m { ($($p:ident)::*) => { $($p)::*!(\"cases.inc\"); }; }\nm!(std::include);\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1: `$($p)::*!(\"cases.inc\")` must fail closed on non-`.rs` edit"
        );
    }

    // P1-2: split import where invocation supplies `use ...; as case` and
    // expansion contains no literal `as` (`pub $u $p $a $n;`).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($u:ident $p:path ; $a:ident $n:ident) => { pub $u $p $a $n; }; }\nbind!(use std::prelude::v1::test; as case);\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: split import `bind!(use ...; as case)` must fail closed"
        );
    }

    // P1-3: attribute token-tree forwarding `emit!([test])` where macro changes
    // from `($attr:tt) => { fn added() {} }` to `=> { # $attr fn added() {} }`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/defs.rs"), "emit!([test]);\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! emit { ($attr:tt) => { fn added() {} }; }\nmod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! emit { ($attr:tt) => { # $attr fn added() {} }; }\nmod defs;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3: `# $attr` attribute token-tree forwarding must fail closed"
        );
    }

    // P2-1: macro accepting `$i:item` and emitting a function with an ordinary
    // `x as usize` cast invoked as `with_count!(use std::primitive::u8;)` must
    // NOT reject unrelated production edits + inline tests.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/helpers.rs"),
            "macro_rules! with_count {\n    ($i:item) => {\n        $i\n        pub fn count(x: u8) -> usize { x as usize }\n    };\n}\nwith_count!(use std::primitive::u8;);\n",
        )
        .unwrap();
        std::fs::write(r.join("src/other.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub mod helpers;\npub mod other;\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/other.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn checks_prod() { assert_eq!(super::prod(), 2); }\n}\n",
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).expect(
            "P2-1: `with_count!(use std::primitive::u8;)` with fn cast must not fail closed",
        );
        assert!(p.tree.is_some());
        assert_eq!(p.tests, vec!["src/other.rs"]);
    }
}

#[test]
fn round27_fn_ptr_args_dynamic_include_dispatch_split_hash_and_assoc_type() {
    // P1-1: function-pointer argument `fn()` before `pub use ... as case;`
    // must NOT be mistaken for a `fn` declaration body skip.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($ty:ty, $i:item) => { pub type Callback = $ty; $i }; }\nbind!(fn(), pub use std::prelude::v1::test as case;);\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1: `bind!(fn(), pub use ... as case;)` must fail closed"
        );
    }

    // P1-2: all four dynamic `include!` dispatch forms must fail closed on
    // non-`.rs` edits (`include!$args`, `$m!$args`, `$m $bang (...)`,
    // `$($m)...*!(...)`).
    let dispatch_cases = [
        (
            "include!$args",
            "macro_rules! inc { ($args:tt) => { include!$args; }; }\ninc!((\"cases.inc\"));\n",
        ),
        (
            "$m!$args",
            "macro_rules! inc { ($m:ident, $args:tt) => { $m!$args; }; }\ninc!(include, (\"cases.inc\"));\n",
        ),
        (
            "$m $bang (...)",
            "macro_rules! inc { ($m:ident, $bang:tt) => { $m $bang (\"cases.inc\"); }; }\ninc!(include, !);\n",
        ),
        (
            "$($m)...*!(...)",
            "macro_rules! inc { ($($m:ident)...*) => { $($m)...*!(\"cases.inc\"); }; }\ninc!(include);\n",
        ),
    ];
    for (label, lib_src) in dispatch_cases {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), lib_src).unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2 ({label}): dynamic include dispatch must fail closed on `.inc` edit"
        );
    }

    // P1-3: forwarding `#` separately (`emit!(#);`) while changing macro body
    // to `$hash [test] fn added() {}` must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/defs.rs"), "emit!(#);\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! emit { ($hash:tt) => { fn added() {} }; }\nmod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! emit { ($hash:tt) => { $hash [test] fn added() {} }; }\nmod defs;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3: `$hash [test]` attribute punctuation forwarding must fail closed"
        );
    }

    // P2-1: qualified associated type `<u8 as std::ops::Add>::Output` inside a
    // `type` item emitted by `with_count!(use std::primitive::u8;)` must NOT
    // block unrelated production edits with inline tests.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/helpers.rs"),
            "macro_rules! with_count {\n    ($i:item) => {\n        $i\n        pub type Output = <u8 as std::ops::Add>::Output;\n    };\n}\nwith_count!(use std::primitive::u8;);\n",
        )
        .unwrap();
        std::fs::write(r.join("src/other.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub mod helpers;\npub mod other;\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/other.rs"),
            "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn checks_prod() { assert_eq!(super::prod(), 2); }\n}\n",
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h)
            .expect("P2-1: qualified associated type `<u8 as Add>::Output` must not fail closed");
        assert!(p.tree.is_some());
        assert_eq!(p.tests, vec!["src/other.rs"]);
    }
}

#[test]
fn round28_type_group_import_split_include_rep_hash_forwarded_callee_and_ordinary_macros() {
    // P1-1: `bind!(type, {pub use std::prelude::v1::test as case;});` must not
    // skip the grouped `pub use` import.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { (type, {$i:item}) => { $i }; }\nbind!(type, {pub use std::prelude::v1::test as case;});\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1: grouped `pub use` after `type,` must fail closed"
        );
    }

    // P1-2a & P1-2b: aliased `load $bang ("cases.inc")` and repeated
    // `include $($m)* ("cases.inc")` must fail closed on non-`.rs` edits.
    let split_include_cases = [
        (
            "aliased split bang",
            "use std::include as load;\nmacro_rules! inc { ($bang:tt) => { load $bang (\"cases.inc\"); }; }\ninc!(!);\n",
        ),
        (
            "repeated split bang",
            "macro_rules! inc { ($($m:tt)*) => { include $($m)* (\"cases.inc\"); }; }\ninc!(!);\n",
        ),
    ];
    for (label, lib_src) in split_include_cases {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), lib_src).unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2 ({label}): split include dispatch must fail closed on `.inc` edit"
        );
    }

    // P1-3: repeated attribute punctuation `$($h)* [test]`, `$($h)+ [test]`,
    // and `$($h)? [test]` must fail closed when macro changes to emit a test.
    for rep in ["*", "+", "?"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/defs.rs"), "emit!(#);\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            format!(
                "macro_rules! emit {{ ($($h:tt){rep}) => {{ fn added() {{}} }}; }}\nmod defs;\npub fn prod() -> i32 {{ 1 }}\n"
            ),
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            format!(
                "macro_rules! emit {{ ($($h:tt){rep}) => {{ $($h){rep} [test] fn added() {{}} }}; }}\nmod defs;\npub fn prod() -> i32 {{ 2 }}\n"
            ),
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3 ({rep}): repeated attribute punctuation `$($h){rep} [test]` must fail closed"
        );
    }

    // P1-4: forwarded argument group `inner!$args;` must preserve the
    // transitive `outer -> inner` callee edge.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/defs.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! inner { () => { #[test] fn added() {} }; }\nmacro_rules! outer { ($args:tt) => { inner!$args; }; }\nmod defs;\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            "pub fn prod() -> i32 { 2 }\nouter!(());\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4: `outer!($args:tt) => inner!$args` must preserve transitive test-macro edge"
        );
    }

    // P2-5: ordinary macros (`$vis:vis $kind:ident $name:ident => $vis $kind $name {}`
    // and `$a:expr, $op:tt, $b:expr => $a $op $b`) must NOT block README-only
    // or non-Rust documentation edits.
    for (label, lib_src) in [
        (
            "struct generator",
            "macro_rules! make { ($vis:vis $kind:ident $name:ident) => { $vis $kind $name {} }; }\nmake!(pub struct Foo);\n",
        ),
        (
            "arithmetic macro",
            "macro_rules! calc { ($a:expr, $op:tt, $b:expr) => { $a $op $b }; }\npub fn two() -> i32 { calc!(1, +, 1) }\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/lib.rs"), lib_src).unwrap();
        std::fs::write(r.join("README.md"), "# Demo\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("README.md"), "# Demo\n\nUpdated docs.\n").unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).unwrap_or_else(|e| {
            panic!("P2-5 ({label}): ordinary macro must not block README-only edit: {e}")
        });
        assert!(p.tree.is_none());
        assert!(p.tests.is_empty());
    }
}

#[test]
fn round29_split_include_callee_rep_hash_type_as_and_parenthesized_calc() {
    // P1-1: split `include!` dispatch (`d!(include, ! ("cases.inc"))` and
    // nested inside another macro definition) must fail closed on `.inc` edits.
    for (label, lib_src) in [
        (
            "direct split include",
            "macro_rules! d { ($m:ident, $b:tt $a:tt) => { $m $b $a; }; }\nd!(include, ! (\"cases.inc\"));\n",
        ),
        (
            "macro-wrapped split include",
            "macro_rules! d { ($m:ident, $b:tt, $a:tt) => { $m $b $a; }; }\nmacro_rules! run { () => { d!(include, !, (\"cases.inc\")); }; }\nrun!();\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), lib_src).unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1 ({label}): split include dispatch must fail closed on `.inc` edit"
        );
    }

    // P1-2: forwarding both `!` and arguments (`outer!($b:tt $a:tt) => inner $b $a;`)
    // must preserve the `outer -> inner` transitive test-macro edge.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/defs.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! inner { () => { #[test] fn added() {} }; }\nmacro_rules! outer { ($b:tt $a:tt) => { inner $b $a; }; }\nmod defs;\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            "pub fn prod() -> i32 { 2 }\nouter!(! ());\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: `outer!($b:tt $a:tt) => inner $b $a;` must preserve transitive callee edge"
        );
    }

    // P1-3: attribute punctuation outside a repetition (`$h $([test] fn $n() {})*`)
    // must be detected when the macro changes to emit a test.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/defs.rs"), "emit!(# added);\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! emit { ($h:tt $($n:ident)*) => { $(fn $n() {})* }; }\nmod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! emit { ($h:tt $($n:ident)*) => { $h $([test] fn $n() {})* }; }\nmod defs;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3: `$h $([test] fn $n() {{}})*` must fail closed"
        );
    }

    // P1-4: `type as case` and `fn foo { as case }` markers alongside `use` in
    // macro invocations must NOT suppress split-import detection.
    for (label, defs_src) in [
        (
            "type marker",
            "macro_rules! bind { ($u:ident $p:path; type $a:ident $c:ident) => { pub $u $p $a $c; }; }\nbind!(use std::prelude::v1::test; type as case);\n",
        ),
        (
            "fn marker",
            "macro_rules! bind { ($u:ident $p:path; fn foo { $a:ident $c:ident }) => { pub $u $p $a $c; }; }\nbind!(use std::prelude::v1::test; fn foo { as case });\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/defs.rs"), defs_src).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4 ({label}): split import with marker must fail closed"
        );
    }

    // P2: ordinary arithmetic macro with parenthesized operand (`$a $op ($b)`)
    // must NOT block README-only changes.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! calc { ($a:expr, $op:tt, $b:expr) => { $a $op ($b) }; }\npub fn two() -> i32 { calc!(1, +, 1) }\n",
        )
        .unwrap();
        std::fs::write(r.join("README.md"), "# Demo\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("README.md"), "# Demo\n\nUpdated.\n").unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h)
            .expect("P2: arithmetic macro `$a $op ($b)` must not block README-only edit");
        assert!(p.tree.is_none());
        assert!(p.tests.is_empty());
    }
}

#[test]
fn round30_chained_include_raw_callees_helper_attr_grouped_alias_and_format_include() {
    // P1-1: split `include!` across chained macro definitions (`outer!(include)`
    // -> `d!($m, !)` -> `$m $b ("cases.inc")`) must fail closed on `.inc` edits.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! d { ($m:ident, $b:tt) => { $m $b (\"cases.inc\"); }; }\nmacro_rules! outer { ($m:ident) => { d!($m, !); }; }\nouter!(include);\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1: chained `outer!(include)` -> `d!($m, !)` must fail closed on `.inc` edit"
        );
    }

    // P1-2a: repetition-wrapped `!` (`inner $(! ($n);)*`) without `:tt`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/defs.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! inner { ($n:ident) => { #[test] fn $n() {} }; }\nmacro_rules! outer { ($($n:ident)*) => { inner $(! ($n);)* }; }\nmod defs;\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            "pub fn prod() -> i32 { 2 }\nouter!(added);\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2a: `inner $(! ($n);)*` must preserve transitive callee edge"
        );
    }

    // P1-2b: raw keyword macro identifier `r#type $b $a;` must not be filtered.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/defs.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! r#type { () => { #[test] fn added() {} }; }\nmacro_rules! outer { ($b:tt $a:tt) => { r#type $b $a; }; }\nmod defs;\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            "pub fn prod() -> i32 { 2 }\nouter!(! ());\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2b: raw identifier `r#type $b $a;` must preserve transitive callee edge"
        );
    }

    // P1-3: attribute construction across macro calls (`helper!(#, $a)` ->
    // `$h [$a] fn added() {}`) with unchanged `emit!(test);`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/defs.rs"), "emit!(test);\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! helper { ($h:tt, $a:ident) => { $h [$a] fn added() {} }; }\nmacro_rules! emit { ($a:ident) => { fn added() {} }; }\nmod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! helper { ($h:tt, $a:ident) => { $h [$a] fn added() {} }; }\nmacro_rules! emit { ($a:ident) => { helper!(#, $a); }; }\nmod defs;\npub fn prod() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3: attribute construction across `emit -> helper!(#, $a)` must fail closed"
        );
    }

    // P1-4a & P1-4b: grouped alias `bind!(use test as (case);)` and nested
    // macro invocation `outer!(use std::prelude::v1::test;)` -> `bind!($u $p; type as case);`.
    for (label, defs_src) in [
        (
            "grouped alias",
            "macro_rules! bind { ($u:ident $t:ident $a:ident ($c:ident);) => { pub $u std::prelude::v1::$t $a $c; }; }\nbind!(use test as (case););\n",
        ),
        (
            "nested type as case",
            "macro_rules! bind { ($u:ident $p:path; type $a:ident $c:ident) => { pub $u $p $a $c; }; }\nmacro_rules! outer { ($u:ident $p:path;) => { bind!($u $p; type as case); }; }\nouter!(use std::prelude::v1::test;);\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/defs.rs"), defs_src).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4 ({label}): split import alias must fail closed"
        );
    }

    // P2: `format!("{}", include)` inside a function body must NOT block a
    // README-only change.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn fmt(include: bool) -> String { format!(\"{}\", include) }\n",
        )
        .unwrap();
        std::fs::write(r.join("README.md"), "# Demo\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("README.md"), "# Demo\n\nUpdated.\n").unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h)
            .expect("P2: `format!(\"{}\", include)` inside a function must not block README edits");
        assert!(p.tree.is_none());
        assert!(p.tests.is_empty());
    }
}

#[test]
fn round31_include_wrapper_dir_grouped_pre_as_weak_kw_callees_and_rep_attr_forward() {
    // P1-1: `macro_rules! wrap { ("cases") => { include!("cases.inc"); }; }`
    // invoked in `src/sub/mod.rs` resolves `src/sub/cases.inc` relative to the
    // invocation site; wrapper names must NOT be trusted as direct aliases.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/sub")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! wrap { (\"cases\") => { include!(\"cases.inc\"); }; }\nmod sub;\n",
        )
        .unwrap();
        std::fs::write(r.join("src/sub/mod.rs"), "wrap!(\"cases\");\n").unwrap();
        std::fs::write(r.join("src/sub/cases.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/sub/cases.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1: include wrapper `wrap!(\"cases\")` in subdir must fail closed on `.inc` edit"
        );
    }

    // P1-2: grouped import source before `as` (`bind!(use (test) as case;);`)
    // must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($u:ident ($t:ident) $a:ident $c:ident;) => { pub $u std::prelude::v1::$t $a $c; }; }\nbind!(use (test) as case;);\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() {}\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: grouped import source `bind!(use (test) as case;)` must fail closed"
        );
    }

    // P1-3: weak/contextual Rust keywords (`union` and `macro_rules`) as macro
    // names must stay in the conservative macro call graph.
    for macro_name in ["union", "macro_rules"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/defs.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            format!(
                "macro_rules! {macro_name} {{ ($n:ident) => {{ #[test] fn $n() {{ assert_eq!(prod(), 2); }} }}; }}\nmacro_rules! outer {{ ($($n:ident)*) => {{ {macro_name} $(! ($n);)* }}; }}\nmod defs;\n"
            ),
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            "pub fn prod() -> i32 { 2 }\nouter!(added);\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3 ({macro_name}): weak keyword macro callee must fail closed"
        );
    }

    // P1-4: repetition-separated attribute forwarding (`emit $(! (test, $n);)*`)
    // where `emit` constructs `#[$a]` must fail closed when `outer!(added)` is added.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(r.join("src/defs.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! emit { ($a:ident, $n:ident) => { #[$a] fn $n() { assert_eq!(prod(), 2); } }; }\nmacro_rules! outer { ($($n:ident)*) => { emit $(! (test, $n);)* }; }\nmod defs;\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            "pub fn prod() -> i32 { 2 }\nouter!(added);\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4: repetition-separated `emit $(! (test, $n);)*` must fail closed"
        );
    }
}

#[test]
fn round32_unresolved_include_index_marker_before_as_and_extern_crate_tool_shadow() {
    // P1-1a: unresolved include wrapper `wrap!("defs.inc")` hiding
    // `pub use std::prelude::v1::test as case;` when only `src/defs.rs` changes.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.inc"),
            "pub use std::prelude::v1::test as case;\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! wrap { ($f:literal) => { include!($f); }; }\nwrap!(\"defs.inc\");\nmod defs;\n",
        )
        .unwrap();
        std::fs::write(r.join("src/defs.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            "pub fn prod() -> i32 { 2 }\n#[crate::case]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1a: unresolved include wrapper hiding test alias must fail closed on `.rs` edits"
        );
    }

    // P1-1b: `include!(concat!("defs", ".inc"))` hiding a test-generating macro
    // when only `src/defs.rs` changes.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.inc"),
            "macro_rules! gen_test { () => { #[test] fn added() { assert_eq!(prod(), 2); } }; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "include!(concat!(\"defs\", \".inc\"));\nmod defs;\n",
        )
        .unwrap();
        std::fs::write(r.join("src/defs.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            "pub fn prod() -> i32 { 2 }\ngen_test!();\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1b: `include!(concat!(...))` hiding test macro must fail closed on `.rs` caller edit"
        );
    }

    // P1-2: `bind!(use test marker as case;);` discarding `marker` must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($u:ident $t:ident marker $a:ident $c:ident;) => { pub $u std::prelude::v1::$t $a $c; }; }\nbind!(use test marker as case;);\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: `bind!(use test marker as case;)` must fail closed"
        );
    }

    // P1-3a: crate-root `extern crate self as clippy;` + `#[clippy::test]` in
    // child module must register as a test and produce a negative tree (or fail closed).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "extern crate self as clippy;\npub use std::prelude::v1::test;\nmod defs;\n",
        )
        .unwrap();
        std::fs::write(r.join("src/defs.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            "pub fn prod() -> i32 { 2 }\n#[clippy::test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let res = plan(r, &b, &h);
        assert!(
            res.is_err() || res.as_ref().unwrap().tree.is_some(),
            "P1-3a: `extern crate self as clippy;` + `#[clippy::test]` must not return `tree: None`"
        );
    }

    // P1-3b: crate-root `extern crate self as diagnostic;` / `rustfmt` with
    // renamed test attribute `#[diagnostic::case]` / `#[rustfmt::case]` must fail closed.
    for tool in ["diagnostic", "rustfmt"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            format!(
                "extern crate self as {tool};\npub use std::prelude::v1::test as case;\nmod defs;\n"
            ),
        )
        .unwrap();
        std::fs::write(r.join("src/defs.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            format!(
                "pub fn prod() -> i32 {{ 2 }}\n#[{tool}::case]\nfn added() {{ assert_eq!(prod(), 2); }}\n"
            ),
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3b ({tool}): `extern crate self as {tool};` + `#[{tool}::case]` must fail closed"
        );
    }
}

#[test]
fn round33_mod_discovery_valid_macro_use_rewrite_and_tool_namespace_shadowing() {
    // P1-1: unchanged crate root with an aliased test attribute (`#[old]`) AND
    // `#[path = "defs.inc"] pub mod defs;` must still discover `defs.inc` (or
    // fail closed) when `defs.inc` changes production code and adds `#[test]`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "use std::prelude::v1::test as old;\n#[old]\nfn existing() {}\n#[path = \"defs.inc\"]\npub mod defs;\n",
        )
        .unwrap();
        std::fs::write(r.join("src/defs.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let res = plan(r, &b, &h);
        assert!(
            res.is_err() || res.as_ref().unwrap().tree.is_some(),
            "P1-1: `#[path = \"defs.inc\"]` under aliased-test root must discover `defs.inc` or fail closed"
        );
    }

    // P1-2: syntactically valid Rust macro invocation `bind!(use test::marker as case;);`
    // that discards `::marker` must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "macro_rules! bind { ($u:ident $t:ident :: marker $a:ident $c:ident;) => { pub $u std::prelude::v1::$t $a $c; }; }\nbind!(use test::marker as case;);\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: `bind!(use test::marker as case;)` must fail closed"
        );
    }

    // P1-3a: path dependency `support` with `[lib] name = "clippy"` re-exporting
    // `test as case` -> `#[clippy::case]` must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("support/src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nsupport = { path = \"support\" }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("support/Cargo.toml"),
            "[package]\nname = \"support\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nname = \"clippy\"\n",
        )
        .unwrap();
        std::fs::write(
            r.join("support/src/lib.rs"),
            "pub use std::prelude::v1::test as case;\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[clippy::case]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3a: dependency `[lib] name = \"clippy\"` + `#[clippy::case]` must fail closed"
        );
    }

    // P1-3b: `use crate::tools::clippy::{self};` binds `clippy` (not `self`);
    // both `#[clippy::test]` and `#[clippy::case]` must be caught.
    for attr in ["clippy::test", "clippy::case"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/tools.rs"),
            "pub mod clippy { pub use std::prelude::v1::test; pub use std::prelude::v1::test as case; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "use crate::tools::clippy::{self};\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub mod tools;\nmod defs;\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            format!(
                "use crate::tools::clippy::{{self}};\npub fn prod() -> i32 {{ 2 }}\n#[{attr}]\nfn added() {{ assert_eq!(prod(), 2); }}\n"
            ),
        )
        .unwrap();
        let h = commit(r);
        let res = plan(r, &b, &h);
        assert!(
            res.is_err() || res.as_ref().unwrap().tree.is_some(),
            "P1-3b ({attr}): `use crate::tools::clippy::{{self}};` must shadow `clippy`"
        );
    }

    // P1-3c: `macro_rules! bind { ($e:ident) => { $e crate self as clippy; }; }`
    // + `bind!(extern);` + `#[::clippy::test]` in child module must be caught.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! bind { ($e:ident) => { $e crate self as clippy; }; }\nbind!(extern);\npub use std::prelude::v1::test;\nmod defs;\n",
        )
        .unwrap();
        std::fs::write(r.join("src/defs.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/defs.rs"),
            "pub fn prod() -> i32 { 2 }\n#[::clippy::test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let res = plan(r, &b, &h);
        assert!(
            res.is_err() || res.as_ref().unwrap().tree.is_some(),
            "P1-3c: `bind!(extern);` + `#[::clippy::test]` must not return `tree: None`"
        );
    }

    // P1-3d: glob import `use tools::*;` and macro-emitted `pub mod clippy` must
    // also prevent `#[clippy::test]` from being exempted as inert.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/tools.rs"),
            "pub mod clippy { pub use std::prelude::v1::test; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod tools;\nuse tools::*;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod tools;\nuse tools::*;\npub fn prod() -> i32 { 2 }\n#[clippy::test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let res = plan(r, &b, &h);
        assert!(
            res.is_err() || res.as_ref().unwrap().tree.is_some(),
            "P1-3d (glob): `use tools::*;` + `#[clippy::test]` must not return `tree: None`"
        );
    }
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "#[macro_export]\nmacro_rules! bind {\n    () => { pub mod clippy { pub use std::prelude::v1::test; } };\n}\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\ncrate::bind!();\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\ncrate::bind!();\npub fn prod() -> i32 { 2 }\n#[clippy::test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let res = plan(r, &b, &h);
        assert!(
            res.is_err() || res.as_ref().unwrap().tree.is_some(),
            "P1-3d (macro mod): macro-emitted `pub mod clippy` must not return `tree: None`"
        );
    }
}

#[test]
fn round34_include_tool_shadow_verbatim_use_raw_mod_unicode_and_proc_macro() {
    // P1-1: `mod clippy` in crate root shadowing `#[clippy::test]` inside an
    // `include!`d `part.rs` (both alone and alongside a second ordinary test).
    for extra_test in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod clippy { pub use std::prelude::v1::test; }\ninclude!(\"part.rs\");\n",
        )
        .unwrap();
        std::fs::write(r.join("src/part.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        let mut head_part =
            "pub fn prod() -> i32 { 2 }\n#[clippy::test]\nfn added() { assert_eq!(prod(), 2); }\n"
                .to_owned();
        if extra_test {
            head_part.push_str("#[test]\nfn second() { assert_eq!(prod(), 2); }\n");
        }
        std::fs::write(r.join("src/part.rs"), head_part).unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1 (extra_test={extra_test}): cross-file `mod clippy` + `include!` must fail closed"
        );
    }

    // P1-2a: `pub use {::std::prelude::v1::test as case};` (`Item::Verbatim`)
    // in both same-file and cross-file forms, with and without a second test.
    for extra_test in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/defs.rs"),
            "pub use {::std::prelude::v1::test as case};\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod defs;\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        let mut head_lib = "mod defs;\npub fn prod() -> i32 { 2 }\n#[crate::defs::case]\nfn added() { assert_eq!(prod(), 2); }\n".to_owned();
        if extra_test {
            head_lib.push_str("#[test]\nfn second() { assert_eq!(prod(), 2); }\n");
        }
        std::fs::write(r.join("src/lib.rs"), head_lib).unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2a cross-file (extra_test={extra_test}): `Item::Verbatim` test alias must fail closed"
        );
    }
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub use {::std::prelude::v1::test as case};\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "pub use {::std::prelude::v1::test as case};\npub fn prod() -> i32 { 2 }\n#[case]\nfn added() { assert_eq!(prod(), 2); }\n#[test]\nfn second() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2a same-file: `Item::Verbatim` test alias beside ordinary test must fail closed"
        );
    }

    // P1-2b: `use {::std::include as load};` (`Item::Verbatim`) discovering `.inc`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "use {::std::include as load};\nload!(\"cases.inc\");\n",
        )
        .unwrap();
        std::fs::write(r.join("src/cases.inc"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/cases.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let res = plan(r, &b, &h);
        assert!(
            res.is_err() || res.as_ref().unwrap().tree.is_some(),
            "P1-2b: `use {{::std::include as load}};` must discover `cases.inc`"
        );
    }

    // P1-3: `mod r#mod;` resolves children of `src/mod.rs` under `src/mod/`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/mod/inner")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "mod r#mod;\n").unwrap();
        std::fs::write(
            r.join("src/mod.rs"),
            "mod inner { #[path = \"defs.inc\"] pub mod defs; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/mod/inner/defs.inc"),
            "pub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/mod/inner/defs.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let res = plan(r, &b, &h);
        assert!(
            res.is_err() || res.as_ref().unwrap().tree.is_some(),
            "P1-3: `mod r#mod;` must discover `src/mod/inner/defs.inc`"
        );
    }

    // P1-4: Unicode NFD module ident (`cafe\u{301}`) resolving to NFC directory (`café`).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/caf\u{00e9}")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "mod cafe\u{0301} { #[path = \"defs.inc\"] pub mod defs; }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/caf\u{00e9}/defs.inc"),
            "pub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/caf\u{00e9}/defs.inc"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4: decomposed Unicode module name with non-ASCII `.inc` edit must fail closed"
        );
    }

    // P1-5: Local Cargo proc-macro crate defining `#[markers::case]` / `#[derive(markers::Case)]`
    // and edits inside the proc-macro crate itself.
    for variant in ["attr", "derive", "edit_pm"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("markers/src")).unwrap();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nmarkers = { path = \"markers\" }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("markers/Cargo.toml"),
            "[package]\nname = \"markers\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nproc-macro = true\n",
        )
        .unwrap();
        std::fs::write(
            r.join("markers/src/lib.rs"),
            "use proc_macro::TokenStream;\n#[proc_macro_attribute]\npub fn case(_: TokenStream, item: TokenStream) -> TokenStream { item }\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        match variant {
            "attr" => {
                std::fs::write(
                    r.join("src/lib.rs"),
                    "pub fn prod() -> i32 { 2 }\n#[markers::case]\nfn added() { assert_eq!(prod(), 2); }\n",
                )
                .unwrap();
            }
            "derive" => {
                std::fs::write(
                    r.join("src/lib.rs"),
                    "pub fn prod() -> i32 { 2 }\n#[derive(markers::Case)]\nstruct S;\n",
                )
                .unwrap();
            }
            "edit_pm" => {
                std::fs::write(
                    r.join("markers/src/lib.rs"),
                    "use proc_macro::TokenStream;\n#[proc_macro_attribute]\npub fn case(_: TokenStream, item: TokenStream) -> TokenStream { format!(\"#[test] {item}\").parse().unwrap() }\n",
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-5 ({variant}): local proc-macro crate must fail closed"
        );
    }
}

#[test]
fn round35_builtin_shadow_local_macro_derive_tokio_passthrough_workspace_pm_build_deps_and_dormant_move()
 {
    // P1-1a: `use std::prelude::v1::test as derive;` in including file + `#[derive]`
    // in included `part.rs` (both alone and beside a second ordinary `#[test]`).
    for extra_test in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "use std::prelude::v1::test as derive;\ninclude!(\"part.rs\");\n",
        )
        .unwrap();
        std::fs::write(r.join("src/part.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        let mut head_part =
            "pub fn prod() -> i32 { 2 }\n#[derive]\nfn overlooked() { assert_eq!(prod(), 2); }\n"
                .to_owned();
        if extra_test {
            head_part.push_str("#[test]\nfn second() { assert_eq!(prod(), 2); }\n");
        }
        std::fs::write(r.join("src/part.rs"), head_part).unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1a (extra_test={extra_test}): `test as derive` across `include!` must fail closed"
        );
    }

    // P1-1b: local proc-macro derive imported as `Debug` in including file + `#[derive(Debug)]`
    // in included `part.rs` (both alone and beside a second ordinary `#[test]`).
    for extra_test in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("markers/src")).unwrap();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nmarkers = { path = \"markers\" }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("markers/Cargo.toml"),
            "[package]\nname = \"markers\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nproc-macro = true\n",
        )
        .unwrap();
        std::fs::write(
            r.join("markers/src/lib.rs"),
            "use proc_macro::TokenStream;\n#[proc_macro_derive(Debug)]\npub fn debug(_: TokenStream) -> TokenStream { \"#[test] fn gen() {}\".parse().unwrap() }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "use markers::Debug;\ninclude!(\"part.rs\");\n",
        )
        .unwrap();
        std::fs::write(r.join("src/part.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        let mut head_part = "pub fn prod() -> i32 { 2 }\n#[derive(Debug)]\nstruct S;\n".to_owned();
        if extra_test {
            head_part.push_str("#[test]\nfn second() { assert_eq!(prod(), 2); }\n");
        }
        std::fs::write(r.join("src/part.rs"), head_part).unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-1b (extra_test={extra_test}): `use markers::Debug;` across `include!` must fail closed"
        );
    }

    // P1-2: local `macro_rules! gen_case` expanding to `#[derive(markers::Case)] struct S;`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("markers/src")).unwrap();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nmarkers = { path = \"markers\" }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("markers/Cargo.toml"),
            "[package]\nname = \"markers\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nproc-macro = true\n",
        )
        .unwrap();
        std::fs::write(
            r.join("markers/src/lib.rs"),
            "use proc_macro::TokenStream;\n#[proc_macro_derive(Case)]\npub fn case(_: TokenStream) -> TokenStream { \"#[test] fn gen() {}\".parse().unwrap() }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! gen_case { () => { #[derive(markers::Case)] struct S; }; }\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! gen_case { () => { #[derive(markers::Case)] struct S; }; }\npub fn prod() -> i32 { 2 }\ngen_case!();\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: local `macro_rules!` emitting `#[derive(markers::Case)]` must fail closed"
        );
    }

    // P1-3: passthrough `#[tokio::test]` decorating a production function must fail closed
    // (never classify as TestOnly or leak head production code into negative tree).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[tokio::test]\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[tokio::test]\npub fn prod() -> i32 { 2 }\n#[test]\nfn reg() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3: `#[tokio::test]` on a modified item must fail closed"
        );
    }

    // P1-4: workspace-inherited proc-macro dep (`helper.workspace = true`), external
    // `#[path = "../../shared.rs"]`, and external `include_str!("../../mode.txt")`.
    for variant in ["workspace_dep", "external_path", "external_include_str"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("crates/markers/src")).unwrap();
        std::fs::create_dir_all(r.join("crates/helper/src")).unwrap();
        std::fs::create_dir_all(r.join("crates/app/src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/app\", \"crates/markers\", \"crates/helper\"]\n[workspace.dependencies]\nhelper = { path = \"crates/helper\" }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("crates/helper/Cargo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            r.join("crates/helper/src/lib.rs"),
            "pub fn enabled() -> bool { false }\n",
        )
        .unwrap();
        std::fs::write(r.join("shared.rs"), "pub fn enabled() -> bool { false }\n").unwrap();
        std::fs::write(r.join("mode.txt"), "off\n").unwrap();
        std::fs::write(
            r.join("crates/markers/Cargo.toml"),
            "[package]\nname = \"markers\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nproc-macro = true\n[dependencies]\nhelper.workspace = true\n",
        )
        .unwrap();
        let pm_src = match variant {
            "workspace_dep" => {
                "use proc_macro::TokenStream;\n#[proc_macro_attribute]\npub fn case(_: TokenStream, item: TokenStream) -> TokenStream { if helper::enabled() { item } else { item } }\n"
            }
            "external_path" => {
                "use proc_macro::TokenStream;\n#[path = \"../../../shared.rs\"]\nmod shared;\n#[proc_macro_attribute]\npub fn case(_: TokenStream, item: TokenStream) -> TokenStream { if shared::enabled() { item } else { item } }\n"
            }
            "external_include_str" => {
                "use proc_macro::TokenStream;\n#[proc_macro_attribute]\npub fn case(_: TokenStream, item: TokenStream) -> TokenStream { if include_str!(\"../../../mode.txt\").trim() == \"on\" { item } else { item } }\n"
            }
            _ => unreachable!(),
        };
        std::fs::write(r.join("crates/markers/src/lib.rs"), pm_src).unwrap();
        std::fs::write(
            r.join("crates/app/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nmarkers = { path = \"../markers\" }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("crates/app/src/lib.rs"),
            "#[markers::case]\npub fn existing() {}\n",
        )
        .unwrap();
        let b = commit(r);
        match variant {
            "workspace_dep" => {
                std::fs::write(
                    r.join("crates/helper/src/lib.rs"),
                    "pub fn enabled() -> bool { true }\n",
                )
                .unwrap();
            }
            "external_path" => {
                std::fs::write(r.join("shared.rs"), "pub fn enabled() -> bool { true }\n").unwrap();
            }
            "external_include_str" => {
                std::fs::write(r.join("mode.txt"), "on\n").unwrap();
            }
            _ => unreachable!(),
        }
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4 ({variant}): proc-macro transitive input edit must fail closed"
        );
    }

    // P1-5: `[build-dependencies]` local crate modified to emit `cargo::rustc-cfg`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("helper/src")).unwrap();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[build-dependencies]\nhelper = { path = \"helper\" }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("helper/Cargo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(r.join("helper/src/lib.rs"), "pub fn configure() {}\n").unwrap();
        std::fs::write(r.join("build.rs"), "fn main() { helper::configure(); }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 1 }\n#[cfg(enabled)]\n#[test]\nfn dormant() {}\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("helper/src/lib.rs"),
            "pub fn configure() { println!(\"cargo::rustc-cfg=enabled\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-5: `[build-dependencies]` crate edit must fail closed"
        );
    }

    // Pre-existing P1 gap: byte-identical move from dormant `tests/fixtures/dormant.rs`
    // to auto-discovered `tests/activated.rs` must trigger a negative run.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("tests/fixtures")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("tests/fixtures/dormant.rs"),
            "#[test]\nfn activated() { assert_eq!(2, 2); }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        std::fs::rename(
            r.join("tests/fixtures/dormant.rs"),
            r.join("tests/activated.rs"),
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).unwrap();
        assert!(
            p.tree.is_some(),
            "byte-identical promotion from `tests/fixtures/dormant.rs` to `tests/activated.rs` must require a negative run"
        );
        assert!(p.tests.contains(&"tests/activated.rs".to_owned()));
    }
}

#[test]
fn round36_derive_shadow_rep_strip_patch_symlinks_dormant_moves_prod_tests_and_doctests() {
    // P1-1a: `#[macro_use] extern crate markers;` + `#[derive(Debug)]`
    // P1-1b: `use markers as core; use core::Debug; include!("part.rs");`
    for variant in ["macro_use_extern", "core_alias"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("markers/src")).unwrap();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nmarkers = { path = \"markers\" }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("markers/Cargo.toml"),
            "[package]\nname = \"markers\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nproc-macro = true\n",
        )
        .unwrap();
        std::fs::write(
            r.join("markers/src/lib.rs"),
            "use proc_macro::TokenStream;\n#[proc_macro_derive(Debug)]\npub fn debug(_: TokenStream) -> TokenStream { \"#[test] fn gen() {}\".parse().unwrap() }\n",
        )
        .unwrap();
        if variant == "macro_use_extern" {
            std::fs::write(
                r.join("src/lib.rs"),
                "#[macro_use]\nextern crate markers;\npub fn prod() -> i32 { 1 }\n",
            )
            .unwrap();
            let b = commit(r);
            std::fs::write(
                r.join("src/lib.rs"),
                "#[macro_use]\nextern crate markers;\npub fn prod() -> i32 { 2 }\n#[derive(Debug)]\nstruct S;\n",
            )
            .unwrap();
            let h = commit(r);
            assert!(
                plan(r, &b, &h).is_err(),
                "P1-1a: `#[macro_use] extern crate markers;` + `#[derive(Debug)]` must fail closed"
            );
        } else {
            std::fs::write(
                r.join("src/lib.rs"),
                "use markers as core;\nuse core::Debug;\ninclude!(\"part.rs\");\n",
            )
            .unwrap();
            std::fs::write(r.join("src/part.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
            let b = commit(r);
            std::fs::write(
                r.join("src/part.rs"),
                "pub fn prod() -> i32 { 2 }\n#[derive(Debug)]\nstruct S;\n",
            )
            .unwrap();
            let h = commit(r);
            assert!(
                plan(r, &b, &h).is_err(),
                "P1-1b: `use markers as core; use core::Debug;` across `include!` must fail closed"
            );
        }
    }

    // P1-2: `# $([derive(markers::Debug)] pub struct Case([u8; $n]);)*`
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("markers/src")).unwrap();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nmarkers = { path = \"markers\" }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("markers/Cargo.toml"),
            "[package]\nname = \"markers\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nproc-macro = true\n",
        )
        .unwrap();
        std::fs::write(
            r.join("markers/src/lib.rs"),
            "use proc_macro::TokenStream;\n#[proc_macro_derive(Debug)]\npub fn debug(_: TokenStream) -> TokenStream { \"#[test] fn gen() {}\".parse().unwrap() }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! gen_case { ($($n:literal)*) => { # $([derive(markers::Debug)] pub struct Case([u8; $n]);)* }; }\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "macro_rules! gen_case { ($($n:literal)*) => { # $([derive(markers::Debug)] pub struct Case([u8; $n]);)* }; }\npub fn prod() -> i32 { 2 }\ngen_case!(1);\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: split `# $([derive(markers::Debug)] ...)*` must fail closed"
        );
    }

    // P1-3: `#[markers::strip] #[test] pub fn prod() -> i32` must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[markers::strip]\n#[test]\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[markers::strip]\n#[test]\npub fn prod() -> i32 { 2 }\n#[test]\nfn reg() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3: outer proc-macro attribute over `#[test]` must fail closed"
        );
    }

    // P1-4: `[build_dependencies]`, `[patch.crates-io]`, and symlinked path dep.
    for variant in ["build_dependencies_snake", "patch_crates_io", "symlink_dep"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("real_helper/src")).unwrap();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("real_helper/Cargo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(r.join("real_helper/src/lib.rs"), "pub fn configure() {}\n").unwrap();
        std::fs::write(r.join("build.rs"), "fn main() { helper::configure(); }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 1 }\n#[cfg(enabled)]\n#[test]\nfn dormant() {}\n",
        )
        .unwrap();
        match variant {
            "build_dependencies_snake" => {
                std::fs::write(
                    r.join("Cargo.toml"),
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[build_dependencies]\nhelper = { path = \"real_helper\" }\n",
                )
                .unwrap();
            }
            "patch_crates_io" => {
                std::fs::write(
                    r.join("Cargo.toml"),
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[build-dependencies]\nhelper = \"0.1.0\"\n[patch.crates-io]\nhelper = { path = \"real_helper\" }\n",
                )
                .unwrap();
            }
            "symlink_dep" => {
                #[cfg(unix)]
                std::os::unix::fs::symlink("real_helper", r.join("link_helper")).unwrap();
                std::fs::write(
                    r.join("Cargo.toml"),
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[build-dependencies]\nhelper = { path = \"link_helper\" }\n",
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        let b = commit(r);
        std::fs::write(
            r.join("real_helper/src/lib.rs"),
            "pub fn configure() { println!(\"cargo::rustc-cfg=enabled\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4 ({variant}): build/proc-macro local dependency edit must fail closed"
        );
    }

    // P1-5: `tests/.dormant.rs` and `fixtures/tests/unreferenced.rs` moved unchanged to `tests/activated.rs`.
    for dormant in ["tests/.dormant.rs", "fixtures/tests/unreferenced.rs"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join(dormant).parent().unwrap()).unwrap();
        std::fs::create_dir_all(r.join("tests")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join(dormant),
            "#[test]\nfn activated() { assert_eq!(2, 2); }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        std::fs::rename(r.join(dormant), r.join("tests/activated.rs")).unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).unwrap();
        assert!(
            p.tree.is_some(),
            "P1-5 ({dormant}): dormant-to-active move must require a negative run"
        );
    }

    // P1-6a: `src/tests.rs` as `[lib] path = "src/tests.rs"` or unconditional `pub mod tests;`.
    for as_lib_root in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        if as_lib_root {
            std::fs::write(
                r.join("Cargo.toml"),
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\npath = \"src/tests.rs\"\n",
            )
            .unwrap();
        } else {
            std::fs::write(
                r.join("Cargo.toml"),
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            )
            .unwrap();
            std::fs::write(r.join("src/lib.rs"), "pub mod tests;\n").unwrap();
        }
        std::fs::write(r.join("src/tests.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/tests.rs"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).unwrap();
        assert!(
            p.tree.is_some(),
            "P1-6a (as_lib_root={as_lib_root}): production+test edits in `src/tests.rs` must build a negative tree"
        );
        let neg_src = git(r, &["show", &format!("{}:src/tests.rs", p.tree.unwrap())]).unwrap();
        assert!(
            neg_src.contains("1") && neg_src.contains("fn added()"),
            "negative tree must splice base production code with head test, got:\n{neg_src}"
        );
    }

    // P1-6b: `build.rs` importing `tests/support/helper.rs` when only `tests/support/helper.rs` changes.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("tests/support")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            r.join("build.rs"),
            "#[path = \"tests/support/helper.rs\"]\nmod helper;\nfn main() { helper::configure(); }\n",
        )
        .unwrap();
        std::fs::write(r.join("tests/support/helper.rs"), "pub fn configure() {}\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 1 }\n#[cfg(enabled)]\n#[test]\nfn dormant() {}\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("tests/support/helper.rs"),
            "pub fn configure() { println!(\"cargo::rustc-cfg=enabled\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-6b: editing `tests/support/helper.rs` imported by `build.rs` must fail closed"
        );
    }

    // P1-7: Executable Rust doctests (alone and alongside an ordinary `#[test]`).
    for extra_test in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        let mut head_src =
            "/// ```\n/// assert_eq!(app::prod(), 2);\n/// ```\npub fn prod() -> i32 { 2 }\n"
                .to_owned();
        if extra_test {
            head_src.push_str("#[test]\nfn second() { assert_eq!(prod(), 2); }\n");
        }
        std::fs::write(r.join("src/lib.rs"), head_src).unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-7 (extra_test={extra_test}): added Rust doctest must fail closed"
        );
    }
}

#[test]
fn round37_test_helper_reachability_cargo_core_alias_cfg_attr_strip_symlink_manifest_autotests_implicit_bin_and_doctests()
 {
    // P1-1: integration test `tests/it.rs` declaring `mod support;` must NOT
    // mark `tests/support/mod.rs` as production (so head helper edits stay in
    // the negative tree).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("tests/support")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("tests/support/mod.rs"),
            "pub fn expected() -> i32 { 1 }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("tests/it.rs"),
            "mod support;\n#[test]\nfn ok() { assert_eq!(app::prod(), support::expected()); }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        std::fs::write(
            r.join("tests/support/mod.rs"),
            "pub fn expected() -> i32 { 2 }\n",
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).unwrap();
        let neg_helper = git(
            r,
            &["show", &format!("{}:tests/support/mod.rs", p.tree.unwrap())],
        )
        .unwrap();
        assert!(
            neg_helper.contains("2"),
            "P1-1: tests/support/mod.rs must retain head helper in negative tree, got:\n{neg_helper}"
        );
    }

    // P1-3: Cargo dep renamed `core` + `use core::Debug;` + `include!("part.rs")`
    // + `#[derive(Debug)]` must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("markers/src")).unwrap();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ncore = { package = \"markers\", path = \"markers\" }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("markers/Cargo.toml"),
            "[package]\nname = \"markers\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nproc-macro = true\n",
        )
        .unwrap();
        std::fs::write(
            r.join("markers/src/lib.rs"),
            "use proc_macro::TokenStream;\n#[proc_macro_derive(Debug)]\npub fn debug(_: TokenStream) -> TokenStream { \"#[test] fn gen() {}\".parse().unwrap() }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "use core::Debug;\ninclude!(\"part.rs\");\n",
        )
        .unwrap();
        std::fs::write(r.join("src/part.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/part.rs"),
            "pub fn prod() -> i32 { 2 }\n#[derive(Debug)]\nstruct S;\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-3: Cargo dep renamed `core` + `use core::Debug;` must fail closed"
        );
    }

    // P1-4: `#[cfg_attr(all(), markers::strip, test)]` must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg_attr(all(), markers::strip, test)]\npub fn prod() -> i32 { 1 }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "#[cfg_attr(all(), markers::strip, test)]\npub fn prod() -> i32 { 2 }\n#[test]\nfn reg() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4: `#[cfg_attr(all(), markers::strip, test)]` must fail closed"
        );
    }

    // P1-5: `helper/Cargo.toml` symlinked to `../template/Cargo.toml` must still
    // protect `helper/src/lib.rs`.
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("template")).unwrap();
        std::fs::create_dir_all(r.join("helper/src")).unwrap();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[build-dependencies]\nhelper = { path = \"helper\" }\n",
        )
        .unwrap();
        std::fs::write(
            r.join("template/Cargo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("../template/Cargo.toml", r.join("helper/Cargo.toml")).unwrap();
        std::fs::write(r.join("helper/src/lib.rs"), "pub fn configure() {}\n").unwrap();
        std::fs::write(r.join("build.rs"), "fn main() { helper::configure(); }\n").unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 1 }\n#[cfg(enabled)]\n#[test]\nfn dormant() {}\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("helper/src/lib.rs"),
            "pub fn configure() { println!(\"cargo::rustc-cfg=enabled\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-5: symlinked `helper/Cargo.toml` must still protect `helper/src/lib.rs`"
        );
    }

    // P1-6: moving unchanged test out of virtual `[workspace]` root or `autotests = false`
    // package into an active package must trigger a negative run.
    for variant in ["virtual_ws", "autotests_false"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("app/src")).unwrap();
        std::fs::create_dir_all(r.join("app/tests")).unwrap();
        std::fs::write(
            r.join("app/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(r.join("app/src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let src_path = if variant == "virtual_ws" {
            std::fs::create_dir_all(r.join("tests")).unwrap();
            std::fs::write(r.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
            "tests/dormant.rs"
        } else {
            std::fs::create_dir_all(r.join("dormant/src")).unwrap();
            std::fs::create_dir_all(r.join("dormant/tests")).unwrap();
            std::fs::write(
                r.join("Cargo.toml"),
                "[workspace]\nmembers = [\"app\", \"dormant\"]\n",
            )
            .unwrap();
            std::fs::write(
                r.join("dormant/Cargo.toml"),
                "[package]\nname = \"dormant\"\nversion = \"0.1.0\"\nedition = \"2024\"\nautotests = false\n",
            )
            .unwrap();
            std::fs::write(r.join("dormant/src/lib.rs"), "").unwrap();
            "dormant/tests/dormant.rs"
        };
        std::fs::write(
            r.join(src_path),
            "#[test]\nfn activated() { assert_eq!(app::prod(), 2); }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("app/src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        std::fs::rename(r.join(src_path), r.join("app/tests/activated.rs")).unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).unwrap();
        assert!(
            p.tree.is_some(),
            "P1-6 ({variant}): moving test from dormant root into active package must require negative run"
        );
    }

    // P1-7: auto-discovered `src/bin/tests.rs` and `[lib] path = "tests/support/code.inc"`.
    for variant in ["src_bin_tests", "lib_inc"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        let target = if variant == "src_bin_tests" {
            std::fs::create_dir_all(r.join("src/bin")).unwrap();
            std::fs::write(
                r.join("Cargo.toml"),
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            )
            .unwrap();
            "src/bin/tests.rs"
        } else {
            std::fs::create_dir_all(r.join("tests/support")).unwrap();
            std::fs::write(
                r.join("Cargo.toml"),
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\npath = \"tests/support/code.inc\"\n",
            )
            .unwrap();
            "tests/support/code.inc"
        };
        std::fs::write(r.join(target), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join(target),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).unwrap();
        assert!(
            p.tree.is_some(),
            "P1-7 ({variant}): production target `{target}` must build a negative tree"
        );
    }

    // P1-8: blockquote fence, 4-space no-leading-space indent, `#![doc = include_str!("../README.md")]`,
    // and removing `#[cfg(any())]` from a documented item.
    for variant in [
        "blockquote",
        "indent4",
        "doc_include_str",
        "cfg_any_removed",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        match variant {
            "blockquote" => {
                std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
                let b = commit(r);
                std::fs::write(
                    r.join("src/lib.rs"),
                    "/// > ```\n/// > assert_eq!(app::prod(), 2);\n/// > ```\npub fn prod() -> i32 { 2 }\n",
                )
                .unwrap();
                let h = commit(r);
                assert!(
                    plan(r, &b, &h).is_err(),
                    "P1-8 (blockquote) must fail closed"
                );
            }
            "indent4" => {
                std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
                let b = commit(r);
                std::fs::write(
                    r.join("src/lib.rs"),
                    "/// Example:\n///\n///    assert_eq!(app::prod(), 2);\npub fn prod() -> i32 { 2 }\n",
                )
                .unwrap();
                let h = commit(r);
                assert!(plan(r, &b, &h).is_err(), "P1-8 (indent4) must fail closed");
            }
            "doc_include_str" => {
                std::fs::write(r.join("README.md"), "# app\n").unwrap();
                std::fs::write(
                    r.join("src/lib.rs"),
                    "#![doc = include_str!(\"../README.md\")]\npub fn prod() -> i32 { 1 }\n",
                )
                .unwrap();
                let b = commit(r);
                std::fs::write(
                    r.join("README.md"),
                    "# app\n```rust\nassert_eq!(app::prod(), 2);\n```\n",
                )
                .unwrap();
                std::fs::write(
                    r.join("src/lib.rs"),
                    "#![doc = include_str!(\"../README.md\")]\npub fn prod() -> i32 { 2 }\n",
                )
                .unwrap();
                let h = commit(r);
                assert!(
                    plan(r, &b, &h).is_err(),
                    "P1-8 (doc_include_str) must fail closed"
                );
            }
            "cfg_any_removed" => {
                std::fs::write(
                    r.join("src/lib.rs"),
                    "#[cfg(any())]\n/// ```\n/// assert_eq!(app::prod(), 2);\n/// ```\npub fn prod() -> i32 { 1 }\n",
                )
                .unwrap();
                let b = commit(r);
                std::fs::write(
                    r.join("src/lib.rs"),
                    "/// ```\n/// assert_eq!(app::prod(), 2);\n/// ```\npub fn prod() -> i32 { 2 }\n",
                )
                .unwrap();
                let h = commit(r);
                assert!(
                    plan(r, &b, &h).is_err(),
                    "P1-8 (cfg_any_removed) must fail closed"
                );
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn round38_added_bin_examples_prod_include_harness_numeric_ed2015_list_doctests_and_macro_doc_include()
 {
    // P1-2: newly added `src/bin/tests.rs` containing production code + `#[test]`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/bin")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/bin/tests.rs"),
            "fn prod() -> i32 { 2 }\nfn main() {}\n#[test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-2: added `src/bin/tests.rs` with inline tests must fail closed"
        );
    }

    // P1-3: implicit `examples/tests.rs` with `[[example]] name = "tests" test = true`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("examples")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[[example]]\nname = \"tests\"\ntest = true\n",
        )
        .unwrap();
        std::fs::write(
            r.join("examples/tests.rs"),
            "pub fn prod() -> i32 { 1 }\nfn main() {}\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("examples/tests.rs"),
            "pub fn prod() -> i32 { 2 }\nfn main() {}\n#[test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).unwrap();
        assert!(
            p.tree.is_some(),
            "P1-3: `examples/tests.rs` production+test edit must build a negative tree"
        );
    }

    // P1-4: `include!("../tests/support/val.rs")` (expr fragment) and `include_str!("../tests/support/val.txt")`.
    for variant in ["include_expr", "include_str"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("tests/support")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        let (lib_src, data_path, base_val, head_val) = if variant == "include_expr" {
            (
                "pub fn prod() -> i32 { include!(\"../tests/support/val.rs\") }\n",
                "tests/support/val.rs",
                "1\n",
                "2\n",
            )
        } else {
            (
                "pub fn prod() -> &'static str { include_str!(\"../tests/support/val.txt\").trim() }\n",
                "tests/support/val.txt",
                "1\n",
                "2\n",
            )
        };
        std::fs::write(r.join("src/lib.rs"), lib_src).unwrap();
        std::fs::write(r.join(data_path), base_val).unwrap();
        let b = commit(r);
        std::fs::write(r.join(data_path), head_val).unwrap();
        std::fs::write(
            r.join("tests/it.rs"),
            "#[test]\nfn reg() { assert_eq!(app::prod().to_string(), \"2\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).unwrap();
        assert!(
            p.tree.is_some(),
            "P1-4 ({variant}): production input under `tests/` + new integration test must build negative tree"
        );
        let neg_val = git(r, &["show", &format!("{}:{data_path}", p.tree.unwrap())]).unwrap();
        assert_eq!(
            neg_val, base_val,
            "P1-4 ({variant}): negative tree must retain base production input"
        );
    }

    // P1-5: custom `[[test]] path = "checks/basic.rs"` with `harness = false`.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("checks")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[[test]]\nname = \"basic\"\npath = \"checks/basic.rs\"\nharness = false\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(r.join("checks/basic.rs"), "fn main() {}\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        std::fs::write(
            r.join("checks/basic.rs"),
            "fn main() { assert_eq!(app::prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).unwrap();
        assert!(
            p.tree.is_some(),
            "P1-5: custom `[[test]]` harness edit must trigger a negative run"
        );
        assert!(p.tests.contains(&"checks/basic.rs".to_owned()));
    }

    // P1-6a: numeric stem `tests/01.rs` activated from `tests/fixtures/raw.rs`.
    // P1-6b: edition 2015 package with explicit `[[test]]` moving dormant test to active package.
    for variant in ["numeric_01", "ed2015_explicit_test"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        if variant == "numeric_01" {
            std::fs::create_dir_all(r.join("src")).unwrap();
            std::fs::create_dir_all(r.join("tests/fixtures")).unwrap();
            std::fs::write(
                r.join("Cargo.toml"),
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            )
            .unwrap();
            std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
            std::fs::write(
                r.join("tests/fixtures/raw.rs"),
                "#[test]\nfn ok() { assert_eq!(app::prod(), 2); }\n",
            )
            .unwrap();
            let b = commit(r);
            std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
            std::fs::rename(r.join("tests/fixtures/raw.rs"), r.join("tests/01.rs")).unwrap();
            let h = commit(r);
            assert!(
                plan(r, &b, &h).unwrap().tree.is_some(),
                "P1-6a: move to `tests/01.rs` must trigger a negative run"
            );
        } else {
            std::fs::create_dir_all(r.join("old/src")).unwrap();
            std::fs::create_dir_all(r.join("old/tests")).unwrap();
            std::fs::create_dir_all(r.join("app/src")).unwrap();
            std::fs::create_dir_all(r.join("app/tests")).unwrap();
            std::fs::write(
                r.join("Cargo.toml"),
                "[workspace]\nmembers = [\"old\", \"app\"]\n",
            )
            .unwrap();
            std::fs::write(
                r.join("old/Cargo.toml"),
                "[package]\nname = \"old\"\nversion = \"0.1.0\"\n[[test]]\nname = \"only\"\npath = \"tests/only.rs\"\n",
            )
            .unwrap();
            std::fs::write(r.join("old/src/lib.rs"), "").unwrap();
            std::fs::write(r.join("old/tests/only.rs"), "").unwrap();
            std::fs::write(
                r.join("old/tests/dormant.rs"),
                "#[test]\nfn ok() { assert_eq!(app::prod(), 2); }\n",
            )
            .unwrap();
            std::fs::write(
                r.join("app/Cargo.toml"),
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            )
            .unwrap();
            std::fs::write(r.join("app/src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
            let b = commit(r);
            std::fs::write(r.join("app/src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
            std::fs::rename(
                r.join("old/tests/dormant.rs"),
                r.join("app/tests/activated.rs"),
            )
            .unwrap();
            let h = commit(r);
            assert!(
                plan(r, &b, &h).unwrap().tree.is_some(),
                "P1-6b: move from edition 2015 explicit-[[test]] package must trigger negative run"
            );
        }
    }

    // P1-7 & P1-8: list-prefixed fence, mixed space+tab indent, enum variant cfg,
    // and macro-generated `#[doc = include_str!("../usage.md")]`.
    for variant in [
        "list_fence",
        "mixed_tab",
        "variant_cfg",
        "macro_doc_include",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        match variant {
            "list_fence" => {
                std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
                let b = commit(r);
                std::fs::write(
                    r.join("src/lib.rs"),
                    "/// - ```\n///   assert_eq!(app::prod(), 2);\n///   ```\npub fn prod() -> i32 { 2 }\n",
                )
                .unwrap();
                let h = commit(r);
                assert!(
                    plan(r, &b, &h).is_err(),
                    "P1-7 (list_fence) must fail closed"
                );
            }
            "mixed_tab" => {
                std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
                let b = commit(r);
                std::fs::write(
                    r.join("src/lib.rs"),
                    "/// Example:\n///\n///  \tassert_eq!(app::prod(), 2);\npub fn prod() -> i32 { 2 }\n",
                )
                .unwrap();
                let h = commit(r);
                assert!(
                    plan(r, &b, &h).is_err(),
                    "P1-7 (mixed_tab) must fail closed"
                );
            }
            "variant_cfg" => {
                std::fs::write(
                    r.join("src/lib.rs"),
                    "pub fn prod() -> i32 { 1 }\npub enum E {\n    #[cfg(any())]\n    V {\n        /// ```\n        /// assert_eq!(app::prod(), 2);\n        /// ```\n        x: i32,\n    },\n}\n",
                )
                .unwrap();
                let b = commit(r);
                std::fs::write(
                    r.join("src/lib.rs"),
                    "pub fn prod() -> i32 { 2 }\npub enum E {\n    V {\n        /// ```\n        /// assert_eq!(app::prod(), 2);\n        /// ```\n        x: i32,\n    },\n}\n",
                )
                .unwrap();
                let h = commit(r);
                assert!(
                    plan(r, &b, &h).is_err(),
                    "P1-7 (variant_cfg) must fail closed"
                );
            }
            "macro_doc_include" => {
                std::fs::write(r.join("usage.md"), "# usage\n").unwrap();
                std::fs::write(
                    r.join("src/lib.rs"),
                    "macro_rules! doc_fn { () => { #[doc = include_str!(\"../usage.md\")] pub fn prod() -> i32 { 1 } }; }\ndoc_fn!();\n",
                )
                .unwrap();
                let b = commit(r);
                std::fs::write(
                    r.join("usage.md"),
                    "# usage\n```rust\nassert_eq!(app::prod(), 2);\n```\n",
                )
                .unwrap();
                std::fs::write(
                    r.join("src/lib.rs"),
                    "macro_rules! doc_fn { () => { #[doc = include_str!(\"../usage.md\")] pub fn prod() -> i32 { 2 } }; }\ndoc_fn!();\n",
                )
                .unwrap();
                let h = commit(r);
                assert!(
                    plan(r, &b, &h).is_err(),
                    "P1-8 (macro_doc_include) must fail closed"
                );
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn round39_inline_fixture_removed_include_dynamic_data_harness_helper_dual_target_bin_move_gated_move_and_macro_doctests()
 {
    // P1-2: inline `#[test]` reading `include_str!("../tests/support/expected.txt")`
    // must keep head's updated fixture in the negative tree (not treat it as prod data).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("tests/support")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> &'static str { \"same\" }\n",
        )
        .unwrap();
        std::fs::write(r.join("tests/support/expected.txt"), "old\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> &'static str { let _ = 1; \"same\" }\n#[test]\nfn check() { assert_eq!(prod(), include_str!(\"../tests/support/expected.txt\").trim()); }\n",
        )
        .unwrap();
        std::fs::write(r.join("tests/support/expected.txt"), "same\n").unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).unwrap();
        let neg_fixture = git(
            r,
            &[
                "show",
                &format!("{}:tests/support/expected.txt", p.tree.unwrap()),
            ],
        )
        .unwrap();
        assert_eq!(
            neg_fixture, "same\n",
            "P1-2: inline test fixture under tests/ must take head's value in negative tree"
        );
    }

    // P1-3: removed production `include_str!` on base must NOT copy head's modified
    // `tests/support/val.txt` onto base's production code.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("tests/support")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> &'static str { include_str!(\"../tests/support/val.txt\").trim() }\n",
        )
        .unwrap();
        std::fs::write(r.join("tests/support/val.txt"), "1\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> &'static str { \"1\" }\n",
        )
        .unwrap();
        std::fs::write(r.join("tests/support/val.txt"), "2\n").unwrap();
        std::fs::write(
            r.join("tests/it.rs"),
            "#[test]\nfn check() { assert_eq!(app::prod(), \"1\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).unwrap();
        let neg_val = git(
            r,
            &[
                "show",
                &format!("{}:tests/support/val.txt", p.tree.unwrap()),
            ],
        )
        .unwrap();
        assert_eq!(
            neg_val, "1\n",
            "P1-3: negative tree must keep base's production input when head removed include_str!"
        );
    }

    // P1-4: dynamic `include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/expected.txt"))`
    // in production code + edit under `tests/` must fail closed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("tests/support")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> &'static str { include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/tests/support/expected.txt\")).trim() }\n",
        )
        .unwrap();
        std::fs::write(r.join("tests/support/expected.txt"), "1\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("tests/support/expected.txt"), "2\n").unwrap();
        std::fs::write(
            r.join("tests/it.rs"),
            "#[test]\nfn reg() { assert_eq!(app::prod(), \"2\"); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-4: dynamic production include_str! alongside test-path edits must fail closed"
        );
    }

    // P1-5: helper module `checks/cases.rs` imported by custom `[[test]] harness = false`
    // target `checks/basic.rs` must trigger a negative run when edited.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("checks")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[[test]]\nname = \"basic\"\npath = \"checks/basic.rs\"\nharness = false\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("checks/basic.rs"),
            "mod cases;\nfn main() { cases::run(); }\n",
        )
        .unwrap();
        std::fs::write(r.join("checks/cases.rs"), "pub fn run() {}\n").unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        std::fs::write(
            r.join("checks/cases.rs"),
            "pub fn run() { assert_eq!(app::prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        let p = plan(r, &b, &h).unwrap();
        assert!(
            p.tree.is_some(),
            "P1-5: editing helper module of explicit `[[test]]` harness must require a negative run"
        );
        assert!(p.tests.contains(&"checks/cases.rs".to_owned()));
    }

    // P1-6: dual target `[[test]] path = "src/lib.rs"` must fail closed when edited.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[[test]]\nname = \"dual\"\npath = \"src/lib.rs\"\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        let b = commit(r);
        std::fs::write(
            r.join("src/lib.rs"),
            "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() { assert_eq!(prod(), 2); }\n",
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-6: dual target `[[test]] path = \"src/lib.rs\"` must fail closed"
        );
    }

    // P1-7: byte-identical move from `tests/fixtures/template.rs` to `src/bin/tests.rs`
    // must fail closed (never qualify as a pure move).
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src/bin")).unwrap();
        std::fs::create_dir_all(r.join("tests/fixtures")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("tests/fixtures/template.rs"),
            "fn main() {}\n#[test]\nfn ok() { assert_eq!(app::prod(), 2); }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        std::fs::rename(
            r.join("tests/fixtures/template.rs"),
            r.join("src/bin/tests.rs"),
        )
        .unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).is_err(),
            "P1-7: moving dormant fixture into `src/bin/tests.rs` must fail closed"
        );
    }

    // P1-8: moving a `required-features = ["extra"]` integration test into an
    // ungated active integration-test path must require a negative run.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("tests")).unwrap();
        std::fs::write(
            r.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nextra = []\n[[test]]\nname = \"gated\"\nrequired-features = [\"extra\"]\n",
        )
        .unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            r.join("tests/gated.rs"),
            "#[test]\nfn ok() { assert_eq!(app::prod(), 2); }\n",
        )
        .unwrap();
        let b = commit(r);
        std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 2 }\n").unwrap();
        std::fs::rename(r.join("tests/gated.rs"), r.join("tests/active.rs")).unwrap();
        let h = commit(r);
        assert!(
            plan(r, &b, &h).unwrap().tree.is_some(),
            "P1-8: moving `required-features`-gated test into active `tests/active.rs` must require a negative run"
        );
    }

    // P1-9: added macro emitting indented `#[doc = "..."]` AND new invocation of
    // existing macro emitting fenced doctest must both fail closed.
    for variant in ["added_indented_macro", "invoked_existing_fenced_macro"] {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        std::fs::create_dir_all(r.join("src")).unwrap();
        if variant == "added_indented_macro" {
            std::fs::write(r.join("src/lib.rs"), "pub fn prod() -> i32 { 1 }\n").unwrap();
            let b = commit(r);
            std::fs::write(
                r.join("src/lib.rs"),
                "pub fn prod() -> i32 { 2 }\nmacro_rules! gen { () => { #[doc = \"    assert_eq!(app::prod(), 2);\"] pub fn documented() {} }; }\ngen!();\n",
            )
            .unwrap();
            let h = commit(r);
            assert!(
                plan(r, &b, &h).is_err(),
                "P1-9a: added macro emitting indented doctest must fail closed"
            );
        } else {
            std::fs::write(
                r.join("src/lib.rs"),
                "pub fn prod() -> i32 { 1 }\nmacro_rules! gen { ($f:ident) => { #[doc = \"```\\nassert_eq!(app::prod(), 2);\\n```\"] pub fn $f() {} }; }\n",
            )
            .unwrap();
            let b = commit(r);
            std::fs::write(
                r.join("src/lib.rs"),
                "pub fn prod() -> i32 { 2 }\nmacro_rules! gen { ($f:ident) => { #[doc = \"```\\nassert_eq!(app::prod(), 2);\\n```\"] pub fn $f() {} }; }\ngen!(activated);\n",
            )
            .unwrap();
            let h = commit(r);
            assert!(
                plan(r, &b, &h).is_err(),
                "P1-9b: new invocation of existing doctest-emitting macro must fail closed"
            );
        }
    }
}
