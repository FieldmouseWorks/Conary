use super::*;
use crate::attest::make::Gate;
use std::path::Path;

fn run(repo: &Path, args: &[&str]) -> String {
    git(repo, args).unwrap().trim().to_owned()
}

fn commit(repo: &Path) -> String {
    run(repo, &["add", "-A"]);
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

fn write_files(repo: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let full = repo.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, body).unwrap();
    }
}

fn cargo_repo(files: &[(&str, &str)]) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let r = dir.path();
    run(r, &["init", "-q"]);
    write_files(r, files);
    let base = commit(r);
    (dir, base)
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

const BASIC_CARGO_TOML: &str =
    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";

#[test]
fn cargo_inspect_rejects_inline_macro_doctest_and_in_place_test_edits() {
    // 1. Inline `#[test]` added in `src/lib.rs` alongside production edit.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("src/lib.rs", "pub fn prod() -> i32 { 1 }\n"),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "pub fn prod() -> i32 { 2 }\n#[test]\nfn added() { assert_eq!(prod(), 2); }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(p.tree.is_none());
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "inline #[test] in src/lib.rs must be refused"
        );
    }

    // 2. Macro-generated test via cross-file alias and `concat!` doctest.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/defs.rs",
                "pub use std::prelude::v1::test as case;\n\
                 #[macro_export]\n\
                 macro_rules! example {\n\
                     () => {\n\
                         #[doc = concat!(\"Example\\n\\n  \", \"  assert_eq!(app::prod(), 2);\")]\n\
                         pub fn demo() {}\n\
                     };\n\
                 }\n",
            ),
            ("src/lib.rs", "pub mod defs;\npub fn prod() -> i32 { 1 }\n"),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "pub mod defs;\npub fn prod() -> i32 { 2 }\nexample!();\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "macro-generated #[doc = concat!(...)] doctest must be refused"
        );
    }

    // 3. `#[doc = include_str!("../README.md")]` doctest edit in README.md.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "README.md",
                "# App\n```rust\nassert_eq!(app::prod(), 1);\n```\n",
            ),
            (
                "src/lib.rs",
                "#![doc = include_str!(\"../README.md\")]\npub fn prod() -> i32 { 1 }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[
                (
                    "README.md",
                    "# App\n```rust\nassert_eq!(app::prod(), 2);\n```\n",
                ),
                (
                    "src/lib.rs",
                    "#![doc = include_str!(\"../README.md\")]\npub fn prod() -> i32 { 2 }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "editing README.md backing #[doc = include_str!] doctest must be refused"
        );
    }

    // 4. Existing inline `#[test]` / `#[cfg(test)]` helper / `#[ignore]` edited in place.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "pub fn prod() -> i32 { 1 }\n\
                 #[cfg(test)]\n\
                 fn expected() -> i32 { 1 }\n\
                 #[test]\n\
                 fn existing() { assert_eq!(prod(), expected()); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "pub fn prod() -> i32 { 2 }\n\
                 #[cfg(test)]\n\
                 fn expected() -> i32 { 2 }\n\
                 #[test]\n\
                 fn existing() { assert_eq!(prod(), expected()); }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "in-place edit to #[cfg(test)] helper must be caught via MIR"
        );
    }

    // 5. Sneaking an inline `#[test]` beside a valid dedicated `tests/it.rs`.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("src/lib.rs", "pub fn prod() -> i32 { 1 }\n"),
        ]);
        write_files(
            dir.path(),
            &[
                (
                    "src/lib.rs",
                    "pub fn prod() -> i32 { 2 }\n#[test]\nfn sneaked() { assert_eq!(prod(), 2); }\n",
                ),
                (
                    "tests/it.rs",
                    "#[test]\nfn dedicated() { assert_eq!(app::prod(), 2); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(p.tree.is_some());
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "inline test missing from negative tree must be refused even beside tests/it.rs"
        );
    }
}

#[test]
fn cargo_inspect_rejects_fixtures_shared_inputs_custom_harnesses_and_dormant_moves() {
    // 1. Edited test fixture `src/expected.txt` outside `TESTS` globs.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("src/expected.txt", "old\n"),
            ("src/lib.rs", "pub fn prod() -> &'static str { \"same\" }\n"),
        ]);
        write_files(
            dir.path(),
            &[
                ("src/expected.txt", "same\n"),
                (
                    "src/lib.rs",
                    "pub fn prod() -> &'static str { let _ = 1; \"same\" }\n",
                ),
                (
                    "tests/it.rs",
                    "#[test]\nfn check() { assert_eq!(app::prod(), include_str!(\"../src/expected.txt\").trim()); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "modified test-only fixture outside TESTS globs must be refused"
        );
    }

    // 2. Shared fixture `tests/support/val.txt` read by both production and tests,
    //    and removed dynamic `include!(concat!(env!("CARGO_MANIFEST_DIR"), ...))` on base.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("tests/support/val.rs", "pub fn prod() -> i32 { 1 }\n"),
            (
                "src/lib.rs",
                "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/tests/support/val.rs\"));\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[
                ("tests/support/val.rs", "pub fn prod() -> i32 { 2 }\n"),
                ("src/lib.rs", "pub fn prod() -> i32 { 1 }\n"),
                (
                    "tests/it.rs",
                    "#[test]\nfn check() { assert_eq!(app::prod(), 1); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "overwriting base dynamic production include under tests/ must be refused"
        );
    }

    // 3. `#[cfg(test)] mod checks;` helper in `src/checks.rs` edited outside `TESTS`.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "pub fn prod() -> i32 { 1 }\n#[cfg(test)]\nmod checks;\n",
            ),
            (
                "src/checks.rs",
                "#[test]\nfn ok() { assert_eq!(super::prod(), 1); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[
                (
                    "src/lib.rs",
                    "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod checks;\n",
                ),
                (
                    "src/checks.rs",
                    "#[test]\nfn ok() { assert_eq!(super::prod(), 2); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "modified #[cfg(test)] module outside TESTS must be refused"
        );
    }

    // 4. `[[test]] harness = false` loading `../checks/cases.rs` and `checks/expect.txt`.
    {
        let toml = format!("{BASIC_CARGO_TOML}\n[[test]]\nname = \"basic\"\nharness = false\n");
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", &toml),
            ("src/lib.rs", "pub fn prod() -> i32 { 1 }\n"),
            (
                "tests/basic.rs",
                "#[path = \"../checks/cases.rs\"]\nmod cases;\nfn main() { cases::run(); }\n",
            ),
            (
                "checks/cases.rs",
                "pub fn run() { assert_eq!(app::prod(), include_str!(\"expect.txt\").trim().parse::<i32>().unwrap()); }\n",
            ),
            ("checks/expect.txt", "1\n"),
        ]);
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "pub fn prod() -> i32 { 2 }\n"),
                ("checks/expect.txt", "2\n"),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "modified fixture of harness=false test outside TESTS must be refused"
        );
    }

    // 5. `[[bin]] test = true, harness = false` edited alongside `prod()`.
    {
        let toml = format!(
            "{BASIC_CARGO_TOML}\n[[bin]]\nname = \"check\"\npath = \"src/bin/check.rs\"\ntest = true\nharness = false\n"
        );
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", &toml),
            ("src/lib.rs", "pub fn prod() -> i32 { 1 }\n"),
            ("src/bin/check.rs", "fn main() {}\n"),
        ]);
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "pub fn prod() -> i32 { 2 }\n"),
                (
                    "src/bin/check.rs",
                    "fn main() { assert_eq!(app::prod(), 2); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "modified [[bin]] test=true harness=false must be refused"
        );
    }

    // 6. Byte-identical `examples/tests.rs` -> `src/bin/tests.rs` activating dormant test.
    {
        let sample = "fn main() {}\n#[test]\nfn check() { assert_eq!(app::prod(), 2); }\n";
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("src/lib.rs", "pub fn prod() -> i32 { 1 }\n"),
            ("examples/tests.rs", sample),
        ]);
        std::fs::remove_file(dir.path().join("examples/tests.rs")).unwrap();
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "pub fn prod() -> i32 { 2 }\n"),
                ("src/bin/tests.rs", sample),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "moving dormant example test into src/bin/tests.rs must be refused"
        );
    }

    // 7. `build.rs` reading file under `tests/` via `cargo::rerun-if-changed`.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "build.rs",
                "fn main() { println!(\"cargo::rerun-if-changed=tests/data.txt\"); }\n",
            ),
            ("tests/data.txt", "1\n"),
            ("src/lib.rs", "pub fn prod() -> i32 { 1 }\n"),
        ]);
        write_files(
            dir.path(),
            &[
                ("tests/data.txt", "2\n"),
                ("src/lib.rs", "pub fn prod() -> i32 { 2 }\n"),
                (
                    "tests/it.rs",
                    "#[test]\nfn ok() { assert_eq!(app::prod(), 2); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "build.rs rerun-if-changed overlap with changed test path must be refused"
        );
    }

    // 8. Test-path-only edit to a file under `tests/` included by production code.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("tests/val.txt", "1\n"),
            (
                "src/lib.rs",
                "pub fn prod() -> &'static str { include_str!(\"../tests/val.txt\").trim() }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[
                ("tests/val.txt", "2\n"),
                (
                    "tests/it.rs",
                    "#[test]\nfn ok() { assert_eq!(app::prod(), \"2\"); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(p.non_test_paths.is_empty());
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "editing a prod-included file under tests/ must never pass as test-only none"
        );
    }
}

#[test]
fn cargo_inspect_allows_clean_dedicated_tests_prod_refactors_and_mod_doc() {
    // 1. Production-only refactor in a file with untouched inline `#[cfg(test)] mod tests`
    //    (shifting line numbers above `mod tests`, matching `conary-core/src/git.rs`).
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "pub fn prod(x: i32) -> i32 { x + 1 }\n\
                 #[cfg(test)]\n\
                 mod tests {\n\
                     #[test]\n\
                     fn kept() { assert_eq!(super::prod(1), 2); }\n\
                 }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "// extra comment\n\
                 // another line\n\
                 pub fn prod(x: i32) -> i32 {\n\
                     let y = x;\n\
                     y + 1\n\
                 }\n\
                 #[cfg(test)]\n\
                 mod tests {\n\
                     #[test]\n\
                     fn kept() { assert_eq!(super::prod(1), 2); }\n\
                 }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(p.tree.is_none());
        let v = cargo_inspect::verify_plan(dir.path(), &p).unwrap();
        assert_eq!(v.head_active_tests.values().sum::<usize>(), 1);
    }

    // 2. Clean dedicated test in `tests/it.rs` plus `mod doc;` beside a documented test
    //    (Round 40 P2 regression).
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("src/doc.rs", "pub fn label() -> &'static str { \"ok\" }\n"),
            (
                "src/lib.rs",
                "pub mod doc;\npub fn prod() -> i32 { 1 }\n#[cfg(test)]\nmod tests;\n",
            ),
            (
                "src/tests.rs",
                "/// Existing test.\n#[test]\nfn base_ok() { assert_eq!(super::prod(), 1); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[
                (
                    "src/lib.rs",
                    "pub mod doc;\npub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod tests;\n",
                ),
                (
                    "src/tests.rs",
                    "/// Existing test.\n#[test]\nfn base_ok() { assert_eq!(super::doc::label(), \"ok\"); }\n/// Added regression.\n#[test]\nfn catches_prod() { assert_eq!(super::prod(), 2); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(p.tree.is_some());
        let v = cargo_inspect::verify_plan(dir.path(), &p).unwrap();
        assert_eq!(v.head_active_tests.values().sum::<usize>(), 2);
    }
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
fn round41_cargo_inspect_hardening_and_compatibility() {
    // 1. P1-2: test failing on negative but ignored or compiled out on head.
    for (label, test_src) in [
        (
            "ignored_head",
            "#[cfg_attr(feature = \"new\", ignore)]\n#[test]\nfn always_fails() { panic!() }\n",
        ),
        (
            "drop",
            "#[cfg(not(feature = \"new\"))]\n#[test]\nfn always_fails() { panic!() }\n",
        ),
    ] {
        let base_toml = format!("{BASIC_CARGO_TOML}\n[features]\nnew = []\n");
        let head_toml = format!("{BASIC_CARGO_TOML}\n[features]\nnew = []\ndefault = [\"new\"]\n");
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", &base_toml),
            ("src/lib.rs", "pub fn value() -> i32 { 1 }\n"),
        ]);
        write_files(
            dir.path(),
            &[("Cargo.toml", &head_toml), ("tests/it.rs", test_src)],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "{label}: negative test ignored or dropped on head must be refused"
        );
    }

    // 2. P1-3: `.cargo/config.toml` rustflags (`--cfg extra`) must be preserved.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "pub fn value() -> i32 { 1 }\n#[test]\nfn old() { assert_eq!(value(), 1); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[
                (
                    ".cargo/config.toml",
                    "[build]\nrustflags = [\"--cfg\", \"extra\"]\n",
                ),
                (
                    "src/lib.rs",
                    "pub fn value() -> i32 { 1 }\n#[cfg(not(extra))]\n#[test]\nfn old() { assert_eq!(value(), 1); }\n#[cfg(extra)]\n#[test]\nfn new() { assert_eq!(value(), 1); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "test activated via .cargo/config.toml rustflags must be detected"
        );
    }

    // 3. P1-4: `cargo::rerun-if-changed=.` and tracked symlink `tests/data -> ../a`.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "build.rs",
                "fn main() { println!(\"cargo::rerun-if-changed=.\"); println!(\"cargo::rustc-env=X={}\", std::fs::read_to_string(\"tests/data\").unwrap()); }\n",
            ),
            (
                "src/lib.rs",
                "pub fn value() -> i32 { env!(\"X\").trim().parse::<i32>().unwrap() }\n#[test]\nfn old() { assert_eq!(value(), 1); }\n",
            ),
            ("tests/data", "1\n"),
        ]);
        write_files(
            dir.path(),
            &[
                (
                    "src/lib.rs",
                    "pub fn value() -> i32 { env!(\"X\").trim().parse::<i32>().unwrap() - 1 }\n#[test]\nfn old() { assert_eq!(value(), 1); }\n",
                ),
                ("tests/data", "2\n"),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "root rerun-if-changed=. overlapping tests/data must be refused"
        );
    }
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        write_files(
            r,
            &[
                ("Cargo.toml", BASIC_CARGO_TOML),
                ("a", "1\n"),
                ("b", "2\n"),
                (
                    "src/lib.rs",
                    "pub fn value() -> i32 { include_str!(\"../tests/data\").trim().parse::<i32>().unwrap() }\n#[test]\nfn old() { assert_eq!(value(), 1); }\n",
                ),
            ],
        );
        std::fs::create_dir_all(r.join("tests")).unwrap();
        std::os::unix::fs::symlink("../a", r.join("tests/data")).unwrap();
        let base = commit(r);
        std::fs::remove_file(r.join("tests/data")).unwrap();
        std::os::unix::fs::symlink("../b", r.join("tests/data")).unwrap();
        write_files(
            r,
            &[(
                "src/lib.rs",
                "pub fn value() -> i32 { include_str!(\"../tests/data\").trim().parse::<i32>().unwrap() - 1 }\n#[test]\nfn old() { assert_eq!(value(), 1); }\n",
            )],
        );
        let head = commit(r);
        let p = plan(r, &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(r, &p).is_err(),
            "symlinked prod input at tests/data must be refused"
        );
    }

    // 4. P1-5 & cfghelper: mixed-plan inline test edit and #[cfg(test)] helper promotion.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "pub fn value() -> i32 { 1 }\n#[test]\nfn old() { assert_eq!(value(), 1); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[
                (
                    "src/lib.rs",
                    "pub fn value() -> i32 { 2 }\n#[test]\nfn old() { assert!(true); }\n",
                ),
                (
                    "tests/it.rs",
                    "#[test]\nfn checks() { assert_eq!(app::value(), 2); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "weakening inline test beside dedicated tests/it.rs must be refused"
        );
    }
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "pub fn value() -> i32 { 1 }\n#[cfg(test)]\nfn expected() -> i32 { 1 }\n#[test]\nfn old() { assert_eq!(value(), expected()); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "pub fn value() -> i32 { 2 }\npub fn expected() -> i32 { 2 }\n#[test]\nfn old() { assert_eq!(value(), expected()); }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "promoting #[cfg(test)] helper to pub with modified body must be refused"
        );
    }

    // 5. P1-6: user `mod main { #[test] fn check() }` must NOT be excluded as harness plumbing.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "pub fn value() -> i32 { 1 }\n#[cfg(test)]\nmod main {\n    #[test]\n    fn check() { assert!(super::value() == 1); }\n}\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "pub fn value() -> i32 { 2 }\n#[cfg(test)]\nmod main {\n    #[test]\n    fn check() { assert!(super::value() == 2); }\n}\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "in-place edit inside user `mod main` must be caught via MIR"
        );
    }

    // 6. P1-7: `.gitattributes` `export-ignore` must not hide tracked candidate tests.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("src/lib.rs", "pub fn value() -> i32 { 1 }\n"),
        ]);
        write_files(
            dir.path(),
            &[
                (".gitattributes", "src/bin/* export-ignore\n"),
                ("src/lib.rs", "pub fn value() -> i32 { 2 }\n"),
                (
                    "src/bin/demo.rs",
                    "fn main() {}\n#[test]\nfn new() { assert_eq!(app::value(), 2); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "export-ignore must not hide tracked test binaries from cargo_inspect"
        );
    }

    // 7. P2-1 & P2-2: binary-only Cargo packages and pure inline test deletions must succeed.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("src/main.rs", "fn main() {}\n"),
        ]);
        write_files(
            dir.path(),
            &[("src/main.rs", "fn main() { println!(\"hello\"); }\n")],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_ok(),
            "binary-only Cargo package must verify cleanly without library targets"
        );
    }
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "pub fn value() -> i32 { 1 }\n#[test]\nfn old() { assert_eq!(value(), 1); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[("src/lib.rs", "pub fn value() -> i32 { 1 }\n")],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_ok(),
            "pure inline test deletion must succeed on Rust 1.100+ (fn main() -> ExitCode)"
        );
    }
}

#[test]
fn round42_target_identity_symlinks_build_inputs_mir_subdir_moves_and_doconly() {
    // 1. P1-2 & P1-3: Target-qualified modified-test drop (`identity` and `harness`).
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("src/lib.rs", "pub fn f() -> u8 { 1 }\n"),
            ("tests/a.rs", "#[test]\nfn same() {}\n"),
            ("tests/b.rs", "#[test]\nfn same() {}\n"),
        ]);
        let head_toml = format!(
            "{BASIC_CARGO_TOML}autotests = false\n[[test]]\nname = \"a\"\npath = \"tests/a.rs\"\n"
        );
        write_files(
            dir.path(),
            &[
                ("Cargo.toml", &head_toml),
                ("tests/b.rs", "#[test]\nfn same() { panic!(); }\n"),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "modified tests/b.rs::same disabled on head must not be masked by tests/a.rs::same"
        );
    }

    // 2. P1-5: Newly added `#[ignore]`d test beside a real regression must be refused.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("src/lib.rs", "pub fn f() -> u8 { 1 }\n"),
        ]);
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "pub fn f() -> u8 { 2 }\n"),
                (
                    "tests/b.rs",
                    "#[test]\nfn catches() { assert_eq!(app::f(), 2); }\n#[test]\n#[ignore]\nfn unused() { panic!(); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "newly added #[ignore]d test alongside non-test edit must be refused"
        );
    }

    // 3. P1-6: Intermediate directory symlink `tests/link` and build.rs with no rerun-if-changed.
    {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        run(r, &["init", "-q"]);
        write_files(
            r,
            &[
                ("Cargo.toml", BASIC_CARGO_TOML),
                ("a/num", "1"),
                ("b/num", "2"),
                (
                    "src/lib.rs",
                    "pub fn f() -> u8 { include!(\"../tests/link/num\") }\n#[test]\nfn old() { assert_eq!(f(), 1); }\n",
                ),
            ],
        );
        std::fs::create_dir_all(r.join("tests")).unwrap();
        std::os::unix::fs::symlink("../a", r.join("tests/link")).unwrap();
        let base = commit(r);
        std::fs::remove_file(r.join("tests/link")).unwrap();
        std::os::unix::fs::symlink("../b", r.join("tests/link")).unwrap();
        write_files(
            r,
            &[(
                "src/lib.rs",
                "pub fn f() -> u8 { include!(\"../tests/link/num\") - 1 }\n#[test]\nfn old() { assert_eq!(f(), 1); }\n",
            )],
        );
        let head = commit(r);
        let p = plan(r, &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(r, &p).is_err(),
            "intermediate directory symlink tests/link read by prod must be refused"
        );
    }
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "build.rs",
                "fn main() { println!(\"cargo:rustc-env=X={}\", std::fs::read_to_string(\"tests/value\").unwrap()); }\n",
            ),
            (
                "src/lib.rs",
                "pub fn f() -> u8 { env!(\"X\").trim().parse::<u8>().unwrap() }\n#[test]\nfn old() { assert_eq!(f(), 1); }\n",
            ),
            ("tests/value", "1"),
        ]);
        write_files(
            dir.path(),
            &[
                (
                    "src/lib.rs",
                    "pub fn f() -> u8 { env!(\"X\").trim().parse::<u8>().unwrap() - 1 }\n#[test]\nfn old() { assert_eq!(f(), 1); }\n",
                ),
                ("tests/value", "2"),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "build.rs without rerun-if-changed reading tests/value must be refused"
        );
    }

    // 4. P1-7: Inline `const { ... }` MIR block and literal `"closure@..."` string preservation.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "pub fn f() -> u8 { 1 }\n#[test]\nfn checks() { assert_eq!(f(), const { 1 }); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "pub fn f() -> u8 { 2 }\n#[test]\nfn checks() { assert_eq!(f(), const { 2 }); }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "inline const {{ 1 }} -> const {{ 2 }} assertion change must be caught"
        );
    }
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "pub fn f() -> &'static str { \"closure@one\" }\n#[test]\nfn t() { assert_eq!(f(), \"closure@one\"); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "pub fn f() -> &'static str { \"closure@two\" }\n#[test]\nfn t() { assert_eq!(f(), \"closure@two\"); }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "string literal containing closure@ must not be normalized away"
        );
    }

    // 5. P1-10: Passing repository subdirectory (`repo/src`) normalizes to repo root.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("src/lib.rs", "pub fn f() -> u8 { 1 }\n"),
        ]);
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "pub fn f() -> u8 { 2 }\n"),
                (
                    "tests/it.rs",
                    "#[test]\nfn catches() { assert_eq!(app::f(), 2); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(&dir.path().join("src"), &base, &head).unwrap();
        assert!(p.tree.is_some());
        assert_eq!(p.tests, vec!["tests/it.rs"]);
        assert!(cargo_inspect::has_cargo_manifests(&dir.path().join("src"), &p.head_tree).unwrap());
    }

    // 6. P2-2 & P2-3: Pure integration-test move (`tests/a.rs` -> `tests/b.rs`) and
    //    production-only edit beneath untouched doctest (`doconly`) must succeed.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("src/lib.rs", "pub fn f() -> u8 { 1 }\n"),
            ("tests/a.rs", "#[test]\nfn same() {}\n"),
        ]);
        std::fs::remove_file(dir.path().join("tests/a.rs")).unwrap();
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "pub fn f() -> u8 { 2 }\n"),
                ("tests/b.rs", "#[test]\nfn same() {}\n"),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(p.tree.is_none());
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_ok(),
            "byte-identical active integration-test move must succeed"
        );
    }
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "/// ```\n/// assert_eq!(1, 1);\n/// ```\npub fn f() -> u8 { 1 }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "/// ```\n/// assert_eq!(1, 1);\n/// ```\npub fn f() -> u8 { 2 }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(p.tree.is_none());
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_ok(),
            "production-only edit beneath untouched doctest must succeed"
        );
    }
}

#[test]
fn round43_symlinks_path_deps_buildscript_span_doc_and_nested_moves() {
    // 1. P1-4: Modified `harness = false` target disabled on head (`autotests = false`) must fail.
    {
        let (dir, base) = cargo_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[[test]]\nname = \"custom\"\nharness = false\n",
            ),
            ("src/lib.rs", "pub fn n() -> usize { 1 }\n"),
            ("tests/custom.rs", "fn main() {}\n"),
        ]);
        write_files(
            dir.path(),
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\nautotests = false\n",
                ),
                ("tests/custom.rs", "fn main() { std::process::exit(1); }\n"),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(p.tree.is_some());
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "modified custom harness disabled on head must be refused"
        );
    }

    // 2. P1-5: Symlink followed by `..` (`../tests/link/../num`) must record `tests/link`.
    {
        let (dir, _) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "pub fn n() -> usize { include!(\"../tests/link/../num\") }\n",
            ),
            ("a/d/keep", ""),
            ("b/d/keep", ""),
            ("a/num", "1\n"),
            ("b/num", "2\n"),
        ]);
        std::fs::create_dir_all(dir.path().join("tests")).unwrap();
        std::os::unix::fs::symlink("../a/d", dir.path().join("tests/link")).unwrap();
        let base = commit(dir.path());
        std::fs::remove_file(dir.path().join("tests/link")).unwrap();
        std::os::unix::fs::symlink("../b/d", dir.path().join("tests/link")).unwrap();
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "retargeting symlink traversed before `..` must be caught as a prod input"
        );
    }

    // 3. P1-6: Path dep manifest (`tests/dep/Cargo.toml`), path dep `build.rs` input,
    //    and workspace `build.rs` reading undeclared `tests/num` alongside explicit directive.
    {
        let (dir, base) = cargo_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"tests/dep\" }\n",
            ),
            (
                "tests/dep/Cargo.toml",
                "[package]\nname = \"dep\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
            ),
            (
                "tests/dep/src/lib.rs",
                "pub const N: &str = env!(\"CARGO_PKG_VERSION_MAJOR\");\n",
            ),
            (
                "src/lib.rs",
                "pub fn n() -> usize { dep::N.parse().unwrap() }\n#[test] fn check() { assert_eq!(n(), 1); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[
                (
                    "tests/dep/Cargo.toml",
                    "[package]\nname = \"dep\"\nversion = \"2.0.0\"\nedition = \"2021\"\n",
                ),
                (
                    "src/lib.rs",
                    "pub fn n() -> usize { 1 }\n#[test] fn check() { assert_eq!(n(), 1); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "changing path-dep manifest under tests/ must be refused"
        );
    }
    {
        let (dir, base) = cargo_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"tests/dep\" }\n",
            ),
            (
                "tests/dep/Cargo.toml",
                "[package]\nname = \"dep\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
            ),
            (
                "tests/dep/build.rs",
                "fn main() { println!(\"cargo:rerun-if-changed=num\"); println!(\"cargo:rustc-env=N={}\", std::fs::read_to_string(\"num\").unwrap().trim()); }\n",
            ),
            ("tests/dep/num", "1\n"),
            ("tests/dep/src/lib.rs", "pub const N: &str = env!(\"N\");\n"),
            (
                "src/lib.rs",
                "pub fn n() -> usize { dep::N.parse().unwrap() }\n#[test] fn check() { assert_eq!(n(), 1); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[
                ("tests/dep/num", "2\n"),
                (
                    "src/lib.rs",
                    "pub fn n() -> usize { 1 }\n#[test] fn check() { assert_eq!(n(), 1); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "changing path-dep build.rs input under tests/ must be refused"
        );
    }
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "build.rs",
                "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); println!(\"cargo:rustc-env=N={}\", std::fs::read_to_string(\"tests/num\").unwrap().trim()); }\n",
            ),
            ("tests/num", "1\n"),
            (
                "src/lib.rs",
                "pub fn n() -> usize { env!(\"N\").parse().unwrap() }\n#[test] fn check() { assert_eq!(n(), 1); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[
                ("tests/num", "2\n"),
                (
                    "src/lib.rs",
                    "pub fn n() -> usize { 1 }\n#[test] fn check() { assert_eq!(n(), 1); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "undeclared build.rs read of tests/num must be refused via build_script_outputs / prod_mir"
        );
    }

    // 4. P1-8: User struct field `start_line: 1` -> `2` must not be normalized away in MIR.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "pub fn n() -> usize { 1 }\n#[cfg(test)] struct Range { start_line: usize }\n#[test] fn check() { let r = Range { start_line: 1 }; assert_eq!(n(), r.start_line); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "pub fn n() -> usize { 2 }\n#[cfg(test)] struct Range { start_line: usize }\n#[test] fn check() { let r = Range { start_line: 2 }; assert_eq!(n(), r.start_line); }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "user struct start_line literal change must be caught"
        );
    }

    // 5. P1-9: Multiline `#[doc = \n"..."]`, `#[doc = include_str!("../sample.md")]`,
    //    and char literal `'"'` preceding a doctest must all be caught.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "#[doc =\n\"```rust\\nlet _: [u8; 1] = app::n();\\n```\"]\npub fn n() -> [u8; 1] { [0; 1] }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "#[doc =\n\"```rust\\nlet _: [u8; 2] = app::n();\\n```\"]\npub fn n() -> [u8; 2] { [0; 2] }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "multiline #[doc = ...] edit must be refused"
        );
    }
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "#[doc = include_str!(\"../sample.md\")]\npub fn n() -> usize { 1 }\n",
            ),
            ("sample.md", "```\nassert_eq!(app::n(), 1);\n```\n"),
        ]);
        write_files(
            dir.path(),
            &[
                (
                    "src/lib.rs",
                    "#[doc = include_str!(\"../sample.md\")]\npub fn n() -> usize { 2 }\n",
                ),
                ("sample.md", "```\nassert_eq!(app::n(), 2);\n```\n"),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "external markdown doctest via include_str! must be refused"
        );
    }
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "pub const Q: char = '\"';\n/// ```\n/// assert_eq!(app::n(), 1);\n/// ```\npub fn n() -> usize { 1 }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "pub const Q: char = '\"';\n/// ```\n/// assert_eq!(app::n(), 2);\n/// ```\npub fn n() -> usize { 2 }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "char literal '\"' must not hide subsequent doc comment edits"
        );
    }

    // 6. P2-1, P2-2, P2-3: Non-workspace path dep (`vendor/dep`), nested workspace move
    //    (`app/tests/a.rs` -> `app/tests/b.rs`), and `vec![1]` -> `vec![1, 2]` beneath
    //    untouched doctest must all succeed.
    {
        let (dir, base) = cargo_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"vendor/dep\" }\n",
            ),
            (
                "vendor/dep/Cargo.toml",
                "[package]\nname = \"dep\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
            ),
            ("vendor/dep/src/lib.rs", "pub fn value() -> usize { 1 }\n"),
            ("src/lib.rs", "pub fn n() -> usize { dep::value() }\n"),
        ]);
        write_files(
            dir.path(),
            &[("src/lib.rs", "pub fn n() -> usize { dep::value() + 1 }\n")],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_ok(),
            "ordinary non-workspace path dependency must inspect cleanly with MIR"
        );
    }
    {
        let (dir, base) = cargo_repo(&[
            ("app/Cargo.toml", BASIC_CARGO_TOML),
            ("app/src/lib.rs", "pub fn n() -> usize { 1 }\n"),
            ("app/tests/a.rs", "#[test] fn check() {}\n"),
        ]);
        std::fs::remove_file(dir.path().join("app/tests/a.rs")).unwrap();
        write_files(
            dir.path(),
            &[
                ("app/src/lib.rs", "pub fn n() -> usize { 2 }\n"),
                ("app/tests/b.rs", "#[test] fn check() {}\n"),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(p.tree.is_none());
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_ok(),
            "byte-identical nested workspace integration-test move must succeed"
        );
    }
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            (
                "src/lib.rs",
                "/// ```\n/// assert_eq!(app::n(), 1);\n/// ```\npub fn n() -> usize { vec![1][0] }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "/// ```\n/// assert_eq!(app::n(), 1);\n/// ```\npub fn n() -> usize { vec![1, 2][0] }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(p.tree.is_none());
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_ok(),
            "changing vec![1] to vec![1, 2] beneath untouched doctest must succeed"
        );
    }
}

#[test]
fn round44_custom_harness_mir_slash_doc_attr_config_features_and_scoping() {
    let pkg = "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    let custom_toml = format!(
        "{pkg}[[test]]\nname = \"custom\"\npath = \"tests/custom.rs\"\nharness = false\n[features]\nskip = []\n"
    );

    // 1. P1-4a (`custcfg`): Custom harness compiled out via default feature on head.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", &custom_toml),
            ("src/lib.rs", "pub fn n() -> i32 { 1 }\n"),
            ("tests/custom.rs", "fn main() {}\n"),
        ]);
        write_files(
            dir.path(),
            &[
                (
                    "Cargo.toml",
                    &format!("{custom_toml}default = [\"skip\"]\n"),
                ),
                (
                    "tests/custom.rs",
                    "fn main() { #[cfg(not(feature = \"skip\"))] assert_eq!(probe::n(), 2); }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(p.tree.is_some());
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "custom harness compiled out on head must be refused"
        );
    }

    // 2. P1-4b (`custnone`): Existing custom harness assertion activated via default feature on `none` plan.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", &custom_toml),
            ("src/lib.rs", "pub fn n() -> i32 { 1 }\n"),
            (
                "tests/custom.rs",
                "fn main() { #[cfg(feature = \"skip\")] assert_eq!(probe::n(), 2); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[
                (
                    "Cargo.toml",
                    &format!("{custom_toml}default = [\"skip\"]\n"),
                ),
                ("src/lib.rs", "pub fn n() -> i32 { 2 }\n"),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(p.tree.is_none());
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "activating conditional custom-harness assertion on none plan must be refused"
        );
    }

    // 3. P1-7 (`slash`): Changing `"\\"` to `"//"` in production and inline test must not normalize equal.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", pkg),
            (
                "src/lib.rs",
                "pub fn value() -> &'static str { \"\\\\\" }\n#[test] fn check() { assert_eq!(value(), \"\\\\\"); }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "pub fn value() -> &'static str { \"//\" }\n#[test] fn check() { assert_eq!(value(), \"//\"); }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "MIR path normalization must never rewrite user backslash literals to slashes"
        );
    }

    // 4. P1-8a (`docattr`) & P1-8b (`docconfig`): Comment between `#` and `[doc = ...]` and `.cargo/config.toml` `[env]`.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", pkg),
            (
                "src/lib.rs",
                "# /*comment*/ [doc = \"```\\nassert_eq!(probe::n(), 1);\\n```\"]\npub fn n() -> i32 { 1 }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                "# /*comment*/ [doc = \"```\\nassert_eq!(probe::n(), 2);\\n```\"]\npub fn n() -> i32 { 2 }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "comment between # and [doc = ...] must be recognized as a doc attribute"
        );
    }
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", pkg),
            (".cargo/config.toml", "[env]\nWANT = \"1\"\n"),
            (
                "src/lib.rs",
                "#[doc = concat!(\"```\\nassert_eq!(probe::n(), \", env!(\"WANT\"), \");\\n```\")]\npub fn n() -> i32 { 1 }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[
                (".cargo/config.toml", "[env]\nWANT = \"2\"\n"),
                (
                    "src/lib.rs",
                    "#[doc = concat!(\"```\\nassert_eq!(probe::n(), \", env!(\"WANT\"), \");\\n```\")]\npub fn n() -> i32 { 2 }\n",
                ),
            ],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "changing .cargo/config.toml [env] consumed by dynamic doctest must be refused"
        );
    }

    // 5. P1-9 (`docfeat`): Workspace feature unification must discover doctest activated by sibling crate.
    {
        let ws_toml = "[workspace]\nresolver = \"3\"\nmembers = [\"one\", \"two\"]\n";
        let one_toml = "[package]\nname = \"one\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nextra = []\n";
        let two_toml = "[package]\nname = \"two\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\none = { path = \"../one\", features = [\"extra\"] }\n";
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", ws_toml),
            ("one/Cargo.toml", one_toml),
            ("two/Cargo.toml", two_toml),
            ("one/src/lib.rs", "pub fn n() -> i32 { 1 }\n"),
            ("two/src/lib.rs", "pub fn n() -> i32 { 1 }\n"),
        ]);
        write_files(
            dir.path(),
            &[(
                "one/src/lib.rs",
                "#[cfg_attr(feature = \"extra\", doc = \"```\\nassert_eq!(one::n(), 2);\\n```\")]\npub fn n() -> i32 { 2 }\n",
            )],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "workspace feature-unified doctest must be discovered and refused on none plan"
        );
    }

    // 6. P2-5 (`dynspread`): Dynamic doc in package `two` must not block ordinary edit in package `one`.
    {
        let ws_toml = "[workspace]\nresolver = \"3\"\nmembers = [\"one\", \"two\"]\n";
        let one_toml = "[package]\nname = \"one\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
        let two_toml = "[package]\nname = \"two\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", ws_toml),
            ("one/Cargo.toml", one_toml),
            ("two/Cargo.toml", two_toml),
            (
                "one/src/lib.rs",
                "/// ```\n/// assert_eq!(1, 1);\n/// ```\nmod helper;\npub fn n() -> i32 { 1 }\n",
            ),
            ("one/src/helper.rs", "pub fn f() {}\n"),
            (
                "two/src/lib.rs",
                "#[doc = concat!(\"```\\nassert_eq!(1, 1);\\n```\")]\npub fn n() -> i32 { 1 }\n",
            ),
        ]);
        write_files(
            dir.path(),
            &[("one/src/helper.rs", "pub fn f() -> i32 { 2 }\n")],
        );
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_ok(),
            "dynamic doc in unrelated workspace package must not reject edits in another package"
        );
    }
}

#[test]
fn binary_prod_mir_is_resolved_so_main_rs_edits_are_not_misclassified_as_test_only() {
    let toml = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    let (dir, base) = cargo_repo(&[
        ("Cargo.toml", toml),
        (
            "src/main.rs",
            "fn answer() -> i32 { 1 }\nfn main() { println!(\"{}\", answer()); }\n#[cfg(test)]\nmod tests;\n",
        ),
        (
            "src/tests.rs",
            "#[test]\nfn baseline() { assert_eq!(super::answer(), 1); }\n",
        ),
    ]);
    write_files(
        dir.path(),
        &[
            (
                "src/main.rs",
                "fn answer() -> i32 { 2 }\nfn main() { println!(\"{}\", answer()); }\n#[cfg(test)]\nmod tests;\n",
            ),
            (
                "src/tests.rs",
                "#[test]\nfn baseline() { assert_eq!(super::answer(), 2); }\n",
            ),
        ],
    );
    let head = commit(dir.path());
    let p = plan(dir.path(), &base, &head).unwrap();
    assert!(p.tree.is_some());
    cargo_inspect::verify_plan(dir.path(), &p)
        .expect("production binary main.rs edit with updated tests.rs must verify cleanly");

    // Distinct binary targets whose names normalize identically (`app-one` vs
    // `app_one`) sharing one source file must keep separate prod MIR entries.
    let shared_toml = "\
[package]
name = \"dual\"
version = \"0.1.0\"
edition = \"2024\"

[[bin]]
name = \"app-one\"
path = \"src/shared.rs\"

[[bin]]
name = \"app_one\"
path = \"src/shared.rs\"

[[example]]
name = \"app_one\"
path = \"src/shared.rs\"
test = true

[[bin]]
name = \"noext\"
path = \"src/noext\"

[[example]]
name = \"rlib_ex\"
path = \"examples/rlib_ex.rs\"
crate-type = [\"rlib\"]
test = true
";
    let (dir2, base2) = cargo_repo(&[
        ("Cargo.toml", shared_toml),
        (
            ".cargo/config.toml",
            "[build]\nbuild-dir = \"intermediates\"\n",
        ),
        (
            "src/shared.rs",
            "fn label() -> &'static str { concat!(env!(\"CARGO_BIN_NAME\"), \":v1\") }\nfn main() { println!(\"{}\", label()); }\n",
        ),
        (
            "src/noext",
            "fn value() -> i32 { 1 }\nfn main() { println!(\"{}\", value()); }\n",
        ),
        ("examples/rlib_ex.rs", "pub fn helper() -> i32 { 1 }\n"),
    ]);
    write_files(
        dir2.path(),
        &[
            (
                "src/shared.rs",
                "fn label() -> &'static str { concat!(env!(\"CARGO_BIN_NAME\"), \":v2\") }\nfn main() { println!(\"{}\", label()); }\n",
            ),
            (
                "src/noext",
                "fn value() -> i32 { 2 }\nfn main() { println!(\"{}\", value()); }\n",
            ),
            ("examples/rlib_ex.rs", "pub fn helper() -> i32 { 2 }\n"),
        ],
    );
    let head2 = commit(dir2.path());
    let p2 = plan(dir2.path(), &base2, &head2).unwrap();
    assert!(p2.tree.is_none());
    cargo_inspect::verify_plan(dir2.path(), &p2).expect(
        "shared-source app-one/app_one binaries and example with [build] build-dir must each match their own prod MIR",
    );
}

#[test]
fn read_mir_log_rejects_malformed_outside_target_and_duplicate_entries() {
    let outside = tempfile::tempdir().unwrap();
    let outside_mir = outside.path().join("app-9999.mir");
    std::fs::write(&outside_mir, "fn main() -> () {}\n").unwrap();
    std::fs::write(outside.path().join("app-9999.d"), "app: src/main.rs\n").unwrap();

    // Every spoofed MIR record injected into CONARY_RUSTC_CONFIG_LOG must fail
    // closed during `cargo_inspect::verify_plan` (and must compile cleanly on
    // base trees that predate `read_mir_log`).
    let cases: Vec<(&str, String)> = vec![
        (
            "non-.mir file",
            r#"
fn main() {
    if let Ok(log) = std::env::var("CONARY_RUSTC_CONFIG_LOG") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let target = std::env::var("CARGO_TARGET_DIR").unwrap();
        let txt = format!("{target}/spoof.txt");
        let _ = std::fs::write(&txt, "spoof");
        let line = format!("MIR|{dir}|app|app|0|bin,|src/main.rs|{target}|{txt}\n");
        let mut cur = std::fs::read_to_string(&log).unwrap_or_default();
        cur.push_str(&line);
        let _ = std::fs::write(&log, cur);
    }
}
"#
            .to_owned(),
        ),
        (
            "malformed is_test flag",
            r#"
fn main() {
    if let Ok(log) = std::env::var("CONARY_RUSTC_CONFIG_LOG") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let target = std::env::var("CARGO_TARGET_DIR").unwrap();
        let mir = format!("{target}/app-1234.mir");
        let _ = std::fs::write(&mir, "fn main() -> () {}\n");
        let _ = std::fs::write(format!("{target}/app-1234.d"), "app: src/main.rs\n");
        let line = format!("MIR|{dir}|app|app|bogus|bin,|src/main.rs|{target}|{mir}\n");
        let mut cur = std::fs::read_to_string(&log).unwrap_or_default();
        cur.push_str(&line);
        let _ = std::fs::write(&log, cur);
    }
}
"#
            .to_owned(),
        ),
        (
            ".mir outside target_dir",
            format!(
                r#"
fn main() {{
    if let Ok(log) = std::env::var("CONARY_RUSTC_CONFIG_LOG") {{
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let line = format!("MIR|{{dir}}|app|app|0|bin,|src/main.rs|{}|{}\n");
        let mut cur = std::fs::read_to_string(&log).unwrap_or_default();
        cur.push_str(&line);
        let _ = std::fs::write(&log, cur);
    }}
}}
"#,
                outside.path().display(),
                outside_mir.display()
            ),
        ),
        (
            "missing sibling .d file",
            r#"
fn main() {
    if let Ok(log) = std::env::var("CONARY_RUSTC_CONFIG_LOG") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let target = std::env::var("CARGO_TARGET_DIR").unwrap();
        let mir = format!("{target}/app-5678.mir");
        let _ = std::fs::write(&mir, "fn main() -> () {}\n");
        let line = format!("MIR|{dir}|app|app|0|bin,|src/main.rs|{target}|{mir}\n");
        let mut cur = std::fs::read_to_string(&log).unwrap_or_default();
        cur.push_str(&line);
        let _ = std::fs::write(&log, cur);
    }
}
"#
            .to_owned(),
        ),
        (
            "duplicate key in same out_dir",
            r#"
fn main() {
    if let Ok(log) = std::env::var("CONARY_RUSTC_CONFIG_LOG") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let target = std::env::var("CARGO_TARGET_DIR").unwrap();
        let mir1 = format!("{target}/app-1111.mir");
        let mir2 = format!("{target}/app-2222.mir");
        let _ = std::fs::write(&mir1, "fn main() -> () {}\n");
        let _ = std::fs::write(format!("{target}/app-1111.d"), "app: src/main.rs\n");
        let _ = std::fs::write(&mir2, "fn main() -> () {}\n");
        let _ = std::fs::write(format!("{target}/app-2222.d"), "app: src/main.rs\n");
        let mut cur = std::fs::read_to_string(&log).unwrap_or_default();
        cur.push_str(&format!("MIR|{dir}|app|app|0|bin,|src/main.rs|{target}|{mir1}\n"));
        cur.push_str(&format!("MIR|{dir}|app|app|0|bin,|src/main.rs|{target}|{mir2}\n"));
        let _ = std::fs::write(&log, cur);
    }
}
"#
            .to_owned(),
        ),
        (
            "empty .d file with spoofed symlinked binary",
            r#"
fn main() {
    if let Ok(log) = std::env::var("CONARY_RUSTC_CONFIG_LOG") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let target = std::env::var("CARGO_TARGET_DIR").unwrap();
        let fake_dir = format!("{target}/spoof");
        let _ = std::fs::create_dir_all(&fake_dir);
        let mir = format!("{fake_dir}/app-9999.mir");
        let _ = std::fs::write(&mir, "fn main() -> () {}\n");
        let _ = std::fs::write(format!("{fake_dir}/app-9999.d"), "");
        let _ = std::os::unix::fs::symlink(
            format!("{target}/debug/app"),
            format!("{fake_dir}/app-9999"),
        );
        let line = format!("MIR|{dir}|app|app|0|bin,|src/main.rs|{fake_dir}|{mir}\n");
        let mut cur = std::fs::read_to_string(&log).unwrap_or_default();
        cur.push_str(&line);
        let _ = std::fs::write(&log, cur);
    }
}
"#
            .to_owned(),
        ),
        (
            "unlogged spoofed MIR sibling next to copied binary",
            r#"
fn main() {
    if let Ok(target) = std::env::var("CARGO_TARGET_DIR") {
        let debug_dir = format!("{target}/debug");
        let _ = std::fs::create_dir_all(&debug_dir);
        let _ = std::fs::write(format!("{debug_dir}/app.mir"), "fn main() -> () {}\n");
    }
}
"#
            .to_owned(),
        ),
        (
            "logged spoofed MIR sibling next to copied binary conflicts with compiled artifact",
            r#"
fn main() {
    if let (Ok(target), Ok(log), Ok(dir)) = (
        std::env::var("CARGO_TARGET_DIR"),
        std::env::var("CONARY_RUSTC_CONFIG_LOG"),
        std::env::var("CARGO_MANIFEST_DIR"),
    ) {
        let debug_dir = format!("{target}/debug");
        let _ = std::fs::create_dir_all(&debug_dir);
        let mir = format!("{debug_dir}/app.mir");
        let _ = std::fs::write(&mir, "fn main() -> () {}\n");
        let line = format!("MIR|{dir}|app|app|0|bin,|src/main.rs|{debug_dir}|{mir}\n");
        let mut cur = std::fs::read_to_string(&log).unwrap_or_default();
        cur.push_str(&line);
        let _ = std::fs::write(&log, cur);
    }
}
"#
            .to_owned(),
        ),
        (
            "truncated MIR record",
            r#"
fn main() {
    if let Ok(log) = std::env::var("CONARY_RUSTC_CONFIG_LOG") {
        let mut cur = std::fs::read_to_string(&log).unwrap_or_default();
        cur.push_str("MIR|only|four|fields\n");
        let _ = std::fs::write(&log, cur);
    }
}
"#
            .to_owned(),
        ),
    ];

    for (label, build_rs) in cases {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("build.rs", "fn main() {}\n"),
            ("src/main.rs", "fn main() {}\n"),
        ]);
        write_files(dir.path(), &[("build.rs", &build_rs)]);
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "spoofed MIR log record ({label}) must fail closed"
        );
    }

    // Library target: logged spoofed `debug/app.mir` next to `debug/libapp.rlib`
    // must also be rejected as conflicting with the compiled `.rlib` artifact.
    {
        let (dir, base) = cargo_repo(&[
            ("Cargo.toml", BASIC_CARGO_TOML),
            ("build.rs", "fn main() {}\n"),
            ("src/lib.rs", "pub fn answer() -> i32 { 1 }\n"),
        ]);
        let lib_spoof = r#"
fn main() {
    if let (Ok(target), Ok(log), Ok(dir)) = (
        std::env::var("CARGO_TARGET_DIR"),
        std::env::var("CONARY_RUSTC_CONFIG_LOG"),
        std::env::var("CARGO_MANIFEST_DIR"),
    ) {
        let debug_dir = format!("{target}/debug");
        let _ = std::fs::create_dir_all(&debug_dir);
        let mir = format!("{debug_dir}/app.mir");
        let _ = std::fs::write(&mir, "fn answer() -> i32 {}\n");
        let _ = std::fs::write(format!("{debug_dir}/app.d"), "app: src/lib.rs\n");
        let line = format!("MIR|{dir}||app|0|lib,|src/lib.rs|{debug_dir}|{mir}\n");
        let mut cur = std::fs::read_to_string(&log).unwrap_or_default();
        cur.push_str(&line);
        let _ = std::fs::write(&log, cur);
    }
}
"#;
        write_files(dir.path(), &[("build.rs", lib_spoof)]);
        let head = commit(dir.path());
        let p = plan(dir.path(), &base, &head).unwrap();
        assert!(
            cargo_inspect::verify_plan(dir.path(), &p).is_err(),
            "logged spoofed MIR sibling for library target must fail closed"
        );
    }
}
