//! End-to-end continuation-session tests for `conary-cmd-plugin`.

use conary_core::plugin::{Answer, Context, FixResult, Limits, Plugin, Problem, Task};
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
