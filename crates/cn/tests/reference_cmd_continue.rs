//! End-to-end continuation-session tests for `conary-cmd-plugin` and `conary-proof-plugin`.

use conary_core::plugin::{
    Answer, Context, FixResult, Limits, Plugin, Problem, REPOSITORY, Task, Verdict,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

fn limits() -> Limits {
    Limits {
        deadline: Duration::from_secs(15),
        response_bytes: 1_048_576,
    }
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn write_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 0755 \"$1\"", "--"])
        .arg(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "failed to create {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    path
}

#[test]
fn cmd_plugin_preserves_continuation_session_and_rejects_mismatch_on_non_judge() {
    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_conary-cmd-plugin");
    let make_wrapper = |name: &str, payload: &str| {
        let script = write_executable(
            dir.path(),
            &format!("{name}-cmd.sh"),
            &format!("#!/bin/sh\nprintf '%s\\n' {}\n", sh_quote(payload)),
        );
        write_executable(
            dir.path(),
            &format!("{name}-wrap.sh"),
            &format!(
                "#!/bin/sh\nexport CONARY_CMD_FIX={}\nexec {}\n",
                sh_quote(&script.display().to_string()),
                sh_quote(bin),
            ),
        )
    };

    let task = Task::Fix {
        repo: "acme/widget".into(),
        pr: 7,
        head: "2".repeat(40),
        problems: vec![Problem::RedCheck {
            check: "lint".into(),
            text: "failed".into(),
        }],
    };
    let cont = Context::Continue {
        session: "fix-session-42".into(),
    };

    // Omitting `session` preserves the requested continuation session.
    let omit_wrap = make_wrapper(
        "omit",
        r#"{"result":{"status":"unable","why":"cannot push"},"answers":[]}"#,
    );
    let omit_resp = Plugin::describe(&omit_wrap, limits())
        .unwrap()
        .call_with(task.clone(), None, cont.clone(), None)
        .unwrap();
    assert_eq!(omit_resp.by.session.as_deref(), Some("fix-session-42"));
    assert!(matches!(
        omit_resp.answer,
        Answer::Fix {
            result: FixResult::Unable { .. },
            ..
        }
    ));

    // Returning the matching continuation session succeeds and preserves it.
    let match_wrap = make_wrapper(
        "match",
        r#"{"session":"fix-session-42","result":{"status":"unable","why":"cannot push"},"answers":[]}"#,
    );
    let match_resp = Plugin::describe(&match_wrap, limits())
        .unwrap()
        .call_with(task.clone(), None, cont.clone(), None)
        .unwrap();
    assert_eq!(match_resp.by.session.as_deref(), Some("fix-session-42"));

    // Returning a different `session` on `Context::Continue` must fail closed.
    let mismatch_wrap = make_wrapper(
        "mismatch",
        r#"{"session":"other-session-99","result":{"status":"unable","why":"cannot push"},"answers":[]}"#,
    );
    let stderr_path = dir.path().join("mismatch.stderr");
    let stderr_file = std::fs::File::create(&stderr_path).unwrap();
    let mismatch_err =
        Plugin::describe_with_stderr(&mismatch_wrap, limits(), None, Some(stderr_file))
            .unwrap()
            .call_with(task, None, cont, None);
    assert!(
        mismatch_err.is_err(),
        "mismatched continuation session must fail closed"
    );
    let stderr_text = std::fs::read_to_string(&stderr_path).unwrap();
    assert!(
        stderr_text.contains("continuation session"),
        "{stderr_text}"
    );
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn proof_plugin_preserves_continuation_session_on_prepare_and_proof() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir(&repo_dir).unwrap();
    git(&repo_dir, &["init"]);
    git(&repo_dir, &["config", "user.name", "Test Operator"]);
    git(&repo_dir, &["config", "user.email", "test@example.invalid"]);
    std::fs::write(repo_dir.join("file.txt"), "ok\n").unwrap();
    git(&repo_dir, &["add", "file.txt"]);
    git(&repo_dir, &["commit", "-m", "initial"]);
    let head = git(&repo_dir, &["rev-parse", "HEAD"]);
    let tree = git(&repo_dir, &["rev-parse", "HEAD^{tree}"]);

    let cfg_path = dir.path().join("proof.json");
    std::fs::write(
        &cfg_path,
        serde_json::to_vec(&serde_json::json!({
            "repos": {"acme/widget": {"checkout": repo_dir, "checks": {"ok": "true"}}}
        }))
        .unwrap(),
    )
    .unwrap();
    let bin = env!("CARGO_BIN_EXE_conary-proof-plugin");
    let wrapper = write_executable(
        dir.path(),
        "proof-cont-wrap.sh",
        &format!(
            "#!/bin/sh\nexport CONARY_PROOF_CONFIG={}\nexec {}\n",
            sh_quote(&cfg_path.display().to_string()),
            sh_quote(bin),
        ),
    );
    let plugin = Plugin::describe(&wrapper, limits()).unwrap();
    let cont = Context::Continue {
        session: "proof-cont-77".into(),
    };

    let prep = plugin
        .call_with(
            Task::Prepare {
                repo: "acme/widget".into(),
                head: head.clone(),
                tree: tree.clone(),
                checks: vec!["ok".into()],
            },
            None,
            cont.clone(),
            None,
        )
        .unwrap();
    assert_eq!(prep.by.session.as_deref(), Some("proof-cont-77"));
    assert!(prep.provenance().expect("v5 provenance").valid());
    assert!(matches!(prep.answer, Answer::Prepare { ready: true, .. }));

    let proof = plugin
        .call_with(
            Task::Proof {
                repo: "acme/widget".into(),
                head,
                tree,
                checks: vec!["ok".into()],
            },
            None,
            cont,
            None,
        )
        .unwrap();
    assert_eq!(proof.by.session.as_deref(), Some("proof-cont-77"));
    assert!(proof.provenance().expect("v5 provenance").valid());
    match proof.answer {
        Answer::Proof { results, .. } => {
            assert_eq!(results.len(), 1);
            assert!(matches!(results[0].verdict, Verdict::Pass));
        }
        other => panic!("unexpected proof answer: {other:?}"),
    }

    // Conformance prepare and proof also preserve a requested continuation session.
    let conf_plugin = Plugin::describe(Path::new(bin), limits()).unwrap();
    let conf_cont = Context::Continue {
        session: "conf-cont-88".into(),
    };
    let conf_prep = conf_plugin
        .call_with(
            Task::Prepare {
                repo: REPOSITORY.into(),
                head: "2".repeat(40),
                tree: "1".repeat(40),
                checks: vec!["fixture-pass".into()],
            },
            None,
            conf_cont.clone(),
            None,
        )
        .unwrap();
    assert_eq!(conf_prep.by.session.as_deref(), Some("conf-cont-88"));
    assert!(conf_prep.provenance().expect("v5 provenance").valid());

    let conf_proof = conf_plugin
        .call_with(
            Task::Proof {
                repo: REPOSITORY.into(),
                head: "2".repeat(40),
                tree: "1".repeat(40),
                checks: vec!["fixture-pass".into()],
            },
            None,
            conf_cont,
            None,
        )
        .unwrap();
    assert_eq!(conf_proof.by.session.as_deref(), Some("conf-cont-88"));
    assert!(conf_proof.provenance().expect("v5 provenance").valid());
}
