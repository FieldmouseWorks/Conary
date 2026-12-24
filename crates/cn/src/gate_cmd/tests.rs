use super::*;
use conary_core::policy::{Class, Paths, Touched};

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn commit(repo: &Path) {
    git(repo, &["add", "-A"]);
    git(
        repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "c",
        ],
    );
}

#[test]
fn load_policy_requires_source_reads_root_from_subdir_and_fails_closed() {
    // Omitting all of --policy, --repo-dir, and --default-policy must fail closed.
    assert!(load_policy(None, None, false, "main").is_err());
    assert!(load_policy(None, None, true, "main").is_ok());

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    std::fs::write(repo.join("README.md"), "hi\n").unwrap();
    commit(repo);

    // Missing refs/remotes/origin/main must fail closed rather than silently
    // falling back to `{}` and dropping custom R2 rules.
    assert!(load_policy(None, Some(repo), false, "main").is_err());

    // Fetch HEAD to refs/remotes/origin/main without `.conary/policy.json`:
    // confirmed absence via `git ls-tree --full-tree` falls back cleanly.
    git(repo, &["fetch", ".", "HEAD:refs/remotes/origin/main"]);
    let fallback = load_policy(None, Some(repo), false, "main").unwrap();
    assert!(fallback.commit.is_some());
    let gh = fallback.policy.classify(
        &"o/r".parse().unwrap(),
        &Paths {
            files: vec![Touched {
                path: ".github/workflows/ci.yml".into(),
                from: None,
            }],
            cut: false,
        },
    );
    assert_eq!(gh.class, Class::R2);

    // Add `.conary/policy.json` on default branch AND a nested subdirectory;
    // passing the nested subdirectory as `--repo-dir` must still load the root
    // policy via `--full-tree`.
    std::fs::create_dir_all(repo.join(".conary")).unwrap();
    std::fs::create_dir_all(repo.join("nested/dir")).unwrap();
    std::fs::write(
        repo.join(".conary/policy.json"),
        r#"{"r2": ["^migrations/"], "live": true}"#,
    )
    .unwrap();
    std::fs::write(repo.join("nested/dir/x.txt"), "x\n").unwrap();
    commit(repo);
    git(repo, &["fetch", ".", "HEAD:refs/remotes/origin/main"]);
    // Candidate working tree tries to remove `migrations/` from r2.
    std::fs::write(repo.join(".conary/policy.json"), r#"{}"#).unwrap();

    for probe in [repo.to_path_buf(), repo.join("nested/dir")] {
        let trusted = load_policy(None, Some(&probe), false, "main").unwrap();
        let mig = trusted.policy.classify(
            &"o/r".parse().unwrap(),
            &Paths {
                files: vec![Touched {
                    path: "migrations/001.sql".into(),
                    from: None,
                }],
                cut: false,
            },
        );
        assert_eq!(mig.class, Class::R2, "probe={}", probe.display());
    }

    // Malformed `.conary/policy.json` on origin/main must fail closed.
    std::fs::write(repo.join(".conary/policy.json"), "not json").unwrap();
    commit(repo);
    git(repo, &["fetch", ".", "HEAD:refs/remotes/origin/main"]);
    assert!(load_policy(None, Some(repo), false, "main").is_err());
}
