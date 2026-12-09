//! End-to-end contract and behavioral tests for the standalone reference
//! plugins (`conary-proof-plugin` and `conary-cmd-plugin`).

use conary_core::plugin::{
    Answer, Choice, Context, Finding, FixResult, Identity, Judgment, Kind, Limits, Plugin, Problem,
    Sandbox, Severity, Task, Trigger, Verdict, WaitWatch,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

fn limits() -> Limits {
    Limits {
        deadline: Duration::from_secs(15),
        response_bytes: 1_048_576,
    }
}

fn cn_plugin_check(path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cn"))
        .args(["plugin", "check"])
        .arg(path)
        .args(["--deadline-ms", "15000", "--response-bytes", "1048576"])
        .output()
        .unwrap()
}

fn write_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    // Write and chmod the script in a short-lived child so this test process
    // never holds a writable fd across another thread's fork() (ETXTBSY).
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

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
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
fn proof_plugin_satisfies_conary_plugin_v5_contract() {
    let bin = Path::new(env!("CARGO_BIN_EXE_conary-proof-plugin"));
    let out = cn_plugin_check(bin);
    assert!(
        out.status.success(),
        "cn plugin check failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["by"]["engine"], "conary-proof");
    assert_eq!(value["checked"], serde_json::json!(["proof", "prepare"]));

    let plugin = Plugin::describe(bin, limits()).unwrap();
    assert_eq!(plugin.kinds(), &[Kind::Proof, Kind::Prepare]);
    let offers = plugin.offers().expect("v5 plugin must declare offers");
    assert!(
        offers.models.is_empty(),
        "proof plugin must declare no models"
    );
    assert_eq!(offers.capabilities.sandbox, Sandbox::Needs);
    assert!(!offers.capabilities.network);
}

#[test]
fn cmd_plugin_satisfies_conary_plugin_v5_contract_default_and_configured() {
    let bin = Path::new(env!("CARGO_BIN_EXE_conary-cmd-plugin"));
    let out = cn_plugin_check(bin);
    assert!(
        out.status.success(),
        "cn plugin check failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["by"]["engine"], "conary-cmd");
    assert_eq!(
        value["checked"],
        serde_json::json!(["review", "fix", "judge"])
    );

    // Also verify conformance when configured with models and all four kinds
    // (including v2 `job`). Conformance must not execute the configured commands.
    let dir = tempfile::tempdir().unwrap();
    let never_run = write_executable(
        dir.path(),
        "never-run.sh",
        "#!/bin/sh\necho 'conformance must not invoke command' >&2\nexit 99\n",
    );
    let cfg_path = dir.path().join("cmd.json");
    let cfg = serde_json::json!({
        "engine": "custom-cmd",
        "models": [{"id": "ref-model", "efforts": ["fast", "deep"]}],
        "capabilities": {"sandbox": "needs", "network": false, "devices": [], "mcp": false},
        "meters": ["session"],
        "commands": {
            "review": [never_run],
            "fix": [never_run],
            "judge": [never_run],
            "job": [never_run]
        }
    });
    std::fs::write(&cfg_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
    let wrapper = write_executable(
        dir.path(),
        "cmd-wrapper.sh",
        &format!(
            "#!/bin/sh\nexport CONARY_CMD_PLUGIN_CONFIG={}\nexec {}\n",
            sh_quote(&cfg_path.display().to_string()),
            sh_quote(&bin.display().to_string()),
        ),
    );
    let out = cn_plugin_check(&wrapper);
    assert!(
        out.status.success(),
        "configured cn plugin check failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["by"]["engine"], "custom-cmd");
    assert_eq!(
        value["checked"],
        serde_json::json!(["review", "fix", "judge", "job"])
    );
}

#[test]
fn proof_plugin_runs_checks_on_exact_requested_tree_and_strips_waiting_env() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir(&repo_dir).unwrap();
    git(&repo_dir, &["init"]);
    git(&repo_dir, &["config", "user.name", "Test Operator"]);
    git(&repo_dir, &["config", "user.email", "test@example.invalid"]);

    std::fs::write(repo_dir.join("state.txt"), "good\n").unwrap();
    git(&repo_dir, &["add", "state.txt"]);
    git(&repo_dir, &["commit", "-m", "first"]);
    let head1 = git(&repo_dir, &["rev-parse", "HEAD"]);
    let tree1 = git(&repo_dir, &["rev-parse", "HEAD^{tree}"]);

    std::fs::write(repo_dir.join("state.txt"), "bad\n").unwrap();
    git(&repo_dir, &["add", "state.txt"]);
    git(&repo_dir, &["commit", "-m", "second"]);
    let tree2 = git(&repo_dir, &["rev-parse", "HEAD^{tree}"]);

    // Dirty the operator's working tree on HEAD (commit 2). The proof plugin
    // must still run against commit 1's exact tree and leave this file untouched.
    std::fs::write(repo_dir.join("state.txt"), "dirty\n").unwrap();

    let cfg_path = dir.path().join("proof.json");
    let cfg = serde_json::json!({
        "repos": {
            "acme/widget": {
                "checkout": repo_dir,
                "checks": {
                    "state-is-good": format!(
                        "[ \"$(cat state.txt)\" = \"good\" ] && [ -z \"${{CONARY_PLUGIN_WAITING:-}}\" ] && [ \"$CONARY_TREE\" = \"{tree1}\" ] && [ \"$CONARY_HEAD\" = \"{head1}\" ] && [ \"$CONARY_CHECK\" = \"state-is-good\" ]"
                    ),
                    "always-fail": "echo 'intentional check failure' >&2; exit 2"
                }
            }
        }
    });
    std::fs::write(&cfg_path, serde_json::to_vec(&cfg).unwrap()).unwrap();

    let bin = env!("CARGO_BIN_EXE_conary-proof-plugin");
    let wrapper = write_executable(
        dir.path(),
        "proof-wrapper.sh",
        &format!(
            "#!/bin/sh\nexport CONARY_PROOF_CONFIG={}\nexec {}\n",
            sh_quote(&cfg_path.display().to_string()),
            sh_quote(bin),
        ),
    );

    let plugin = Plugin::describe(&wrapper, limits()).unwrap();

    // Prepare succeeds when commit and tree match.
    let prep = plugin
        .call(Task::Prepare {
            repo: "acme/widget".into(),
            head: head1.clone(),
            tree: tree1.clone(),
            checks: vec!["state-is-good".into()],
        })
        .unwrap();
    match prep.answer {
        Answer::Prepare { ready, slot, why } => {
            assert!(ready, "{why}");
            assert!(slot, "{why}");
            assert!(!why.trim().is_empty());
        }
        other => panic!("unexpected prepare answer: {other:?}"),
    }

    // Prepare reports not ready when commit is missing locally.
    let missing = plugin
        .call(Task::Prepare {
            repo: "acme/widget".into(),
            head: "9".repeat(40),
            tree: tree1.clone(),
            checks: vec!["state-is-good".into()],
        })
        .unwrap();
    match missing.answer {
        Answer::Prepare { ready, slot, .. } => {
            assert!(!ready);
            assert!(!slot);
        }
        other => panic!("unexpected prepare answer: {other:?}"),
    }

    // Prepare fails closed when head's tree disagrees with requested tree.
    assert!(
        plugin
            .call(Task::Prepare {
                repo: "acme/widget".into(),
                head: head1.clone(),
                tree: tree2.clone(),
                checks: vec!["state-is-good".into()],
            })
            .is_err()
    );

    // Proof runs under a WaitWatch (so CONARY_PLUGIN_WAITING is passed to the
    // plugin and must be stripped before spawning checks).
    let marker = dir.path().join("wait.marker");
    let mut on_change = |_waiting: bool, _waited: Duration| Ok(());
    let mut watch = WaitWatch {
        marker: &marker,
        cap: Duration::from_secs(5),
        on_change: &mut on_change,
    };
    let proof = plugin
        .call_watched(
            Task::Proof {
                repo: "acme/widget".into(),
                head: head1.clone(),
                tree: tree1.clone(),
                checks: vec!["state-is-good".into(), "always-fail".into()],
            },
            None,
            Context::Fresh,
            None,
            Some(&mut watch),
        )
        .unwrap();
    match proof.answer {
        Answer::Proof { head, results } => {
            assert_eq!(head.as_deref(), Some(head1.as_str()));
            assert_eq!(results.len(), 2);
            let pass = results.iter().find(|r| r.check == "state-is-good").unwrap();
            assert!(matches!(pass.verdict, Verdict::Pass), "{pass:?}");
            let fail = results.iter().find(|r| r.check == "always-fail").unwrap();
            assert!(matches!(fail.verdict, Verdict::Fail), "{fail:?}");
            assert!(
                fail.why.contains("intentional check failure"),
                "{}",
                fail.why
            );
        }
        other => panic!("unexpected proof answer: {other:?}"),
    }

    // Operator's dirty checkout is untouched and no detached worktree leaked.
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("state.txt")).unwrap(),
        "dirty\n"
    );
    let worktrees = git(&repo_dir, &["worktree", "list", "--porcelain"]);
    assert_eq!(
        worktrees
            .lines()
            .filter(|l| l.starts_with("worktree "))
            .count(),
        1,
        "{worktrees}"
    );

    // Tree mismatch, unknown check, and unconfigured repo all fail closed.
    assert!(
        plugin
            .call(Task::Proof {
                repo: "acme/widget".into(),
                head: head1.clone(),
                tree: tree2,
                checks: vec!["state-is-good".into()],
            })
            .is_err()
    );
    assert!(
        plugin
            .call(Task::Proof {
                repo: "acme/widget".into(),
                head: head1.clone(),
                tree: tree1.clone(),
                checks: vec!["unconfigured".into()],
            })
            .is_err()
    );
    assert!(
        plugin
            .call(Task::Proof {
                repo: "other/repo".into(),
                head: head1,
                tree: tree1,
                checks: vec!["state-is-good".into()],
            })
            .is_err()
    );
}

#[test]
fn cmd_plugin_delegates_review_fix_judge_and_enforces_v5_contract() {
    let dir = tempfile::tempdir().unwrap();
    let review_script = write_executable(
        dir.path(),
        "review.sh",
        r#"#!/bin/sh
set -eu
body="$(cat)"
[ -z "${CONARY_PLUGIN_WAITING:-}" ]
[ "$CONARY_PLUGIN_KIND" = "review" ]
printf '%s' "$body" | grep -q '"repo":"acme/widget"'
printf '{"model":"ref-model","findings":[{"path":"src/lib.rs","line":7,"severity":"p2","text":"check bounds"}]}\n'
"#,
    );
    let fix_script = write_executable(
        dir.path(),
        "fix.sh",
        r#"#!/bin/sh
set -eu
[ -z "${CONARY_PLUGIN_WAITING:-}" ]
[ "$CONARY_PLUGIN_KIND" = "fix" ]
printf '{"model":"ref-model","result":{"status":"unchanged"},"answers":[{"problem":0,"fixed":false,"reply":"already guarded"}]}\n'
"#,
    );
    let judge_script = write_executable(
        dir.path(),
        "judge.sh",
        r#"#!/bin/sh
set -eu
[ -z "${CONARY_PLUGIN_WAITING:-}" ]
[ "$CONARY_PLUGIN_KIND" = "judge" ]
[ "$CONARY_PLUGIN_MODEL" = "ref-model" ]
[ "$CONARY_PLUGIN_EFFORT" = "fast" ]
printf '{"verdict":"pass","why":"independent check ok"}\n'
"#,
    );
    let job_script = write_executable(
        dir.path(),
        "job.sh",
        r#"#!/bin/sh
set -eu
[ "$CONARY_PLUGIN_KIND" = "job" ]
printf '{"summary":"finished cleanly","next":{"step":"done"}}\n'
"#,
    );

    let cfg_path = dir.path().join("cmd.json");
    let cfg = serde_json::json!({
        "engine": "standalone-cmd",
        "models": [{"id": "ref-model", "efforts": ["fast", "deep"]}],
        "capabilities": {"sandbox": "needs", "network": false, "devices": [], "mcp": false},
        "meters": [],
        "commands": {
            "review": [review_script],
            "fix": [fix_script],
            "judge": [judge_script],
            "job": [job_script]
        }
    });
    std::fs::write(&cfg_path, serde_json::to_vec(&cfg).unwrap()).unwrap();

    let bin = env!("CARGO_BIN_EXE_conary-cmd-plugin");
    let wrapper = write_executable(
        dir.path(),
        "cmd-wrapper.sh",
        &format!(
            "#!/bin/sh\nexport CONARY_CMD_PLUGIN_CONFIG={}\nexec {}\n",
            sh_quote(&cfg_path.display().to_string()),
            sh_quote(bin),
        ),
    );

    let base = "1".repeat(40);
    let head = "2".repeat(40);
    let digest = "a".repeat(64);
    let author = Identity {
        engine: "author-engine".into(),
        session: Some("author-session".into()),
    };

    // Review (under WaitWatch to prove CONARY_PLUGIN_WAITING is stripped).
    let review_plugin = Plugin::describe(&wrapper, limits()).unwrap();
    let marker = dir.path().join("cmd.waiting");
    let mut on_change = |_waiting: bool, _waited: Duration| Ok(());
    let mut watch = WaitWatch {
        marker: &marker,
        cap: Duration::from_secs(5),
        on_change: &mut on_change,
    };
    let rev = review_plugin
        .call_watched(
            Task::Review {
                repo: "acme/widget".into(),
                pr: 42,
                base: base.clone(),
                head: head.clone(),
                author: author.clone(),
            },
            None,
            Context::Fresh,
            None,
            Some(&mut watch),
        )
        .unwrap();
    match rev.answer {
        Answer::Review { findings } => {
            assert_eq!(findings.len(), 1);
            assert_eq!(findings[0].path, "src/lib.rs");
            assert_eq!(findings[0].line, 7);
            assert_eq!(findings[0].severity, Severity::P2);
        }
        other => panic!("unexpected review answer: {other:?}"),
    }

    // Fix.
    let fix_plugin = Plugin::describe(&wrapper, limits()).unwrap();
    let fixed = fix_plugin
        .call(Task::Fix {
            repo: "acme/widget".into(),
            pr: 42,
            head: head.clone(),
            problems: vec![Problem::Finding {
                finding: Finding {
                    path: "src/lib.rs".into(),
                    line: 7,
                    severity: Severity::P2,
                    text: "check bounds".into(),
                },
            }],
        })
        .unwrap();
    match fixed.answer {
        Answer::Fix {
            result: FixResult::Unchanged,
            answers: Some(answers),
        } => {
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].problem, 0);
            assert!(!answers[0].fixed);
            assert_eq!(answers[0].reply, "already guarded");
        }
        other => panic!("unexpected fix answer: {other:?}"),
    }

    // Judge with explicit choice on a fresh handle.
    let judge_plugin = Plugin::describe(&wrapper, limits()).unwrap();
    let judged = judge_plugin
        .call_with(
            Task::Judge {
                repo: "acme/widget".into(),
                pr: 42,
                head: head.clone(),
                against: "criteria".into(),
                author: author.clone(),
                reviewers: vec![],
                why: vec![Trigger::Asked],
                context: digest.clone(),
            },
            Some(Choice {
                engine: "standalone-cmd".into(),
                model: Some("ref-model".into()),
                effort: Some("fast".into()),
            }),
            Context::Fresh,
            None,
        )
        .unwrap();
    match judged.answer {
        Answer::Judge {
            verdict: Judgment::Pass,
            why,
        } => assert_eq!(why, "independent check ok"),
        other => panic!("unexpected judge answer: {other:?}"),
    }
    let exec = judged.execution.expect("v5 execution provenance");
    assert_eq!(exec.model.as_deref(), Some("ref-model"));
    assert_eq!(exec.effort.as_deref(), Some("fast"));

    // Job.
    let job_plugin = Plugin::describe(&wrapper, limits()).unwrap();
    let job = job_plugin
        .call(Task::Job {
            repo: "acme/widget".into(),
            workdir: ".".into(),
            prompt: "summarize".into(),
            model: Some("ref-model".into()),
            effort: Some("fast".into()),
        })
        .unwrap();
    assert!(matches!(job.answer, Answer::Job { .. }));

    // A judge command that reuses the author's session must be rejected.
    let bad_session_script = write_executable(
        dir.path(),
        "bad-session.sh",
        "#!/bin/sh\nprintf '{\"verdict\":\"pass\",\"why\":\"self\",\"session\":\"author-session\"}\\n'\n",
    );
    let bad_session_wrapper = write_executable(
        dir.path(),
        "bad-session-wrapper.sh",
        &format!(
            "#!/bin/sh\nexport CONARY_CMD_JUDGE={}\nexec {}\n",
            sh_quote(&bad_session_script.display().to_string()),
            sh_quote(bin),
        ),
    );
    let bad_session_plugin = Plugin::describe(&bad_session_wrapper, limits()).unwrap();
    assert!(
        bad_session_plugin
            .call(Task::Judge {
                repo: "acme/widget".into(),
                pr: 42,
                head: head.clone(),
                against: "criteria".into(),
                author: author.clone(),
                reviewers: vec![],
                why: vec![Trigger::Asked],
                context: digest.clone(),
            })
            .is_err()
    );

    // A judge command that claims a different model than negotiated must be rejected.
    let wrong_model_script = write_executable(
        dir.path(),
        "wrong-model.sh",
        "#!/bin/sh\nprintf '{\"verdict\":\"pass\",\"why\":\"ok\",\"model\":\"other-model\"}\\n'\n",
    );
    let bad_model_cfg = dir.path().join("bad-model.json");
    std::fs::write(
        &bad_model_cfg,
        serde_json::to_vec(&serde_json::json!({
            "models": [{"id": "ref-model", "efforts": ["fast"]}],
            "commands": {"judge": [wrong_model_script]}
        }))
        .unwrap(),
    )
    .unwrap();
    let bad_model_wrapper = write_executable(
        dir.path(),
        "bad-model-wrapper.sh",
        &format!(
            "#!/bin/sh\nexport CONARY_CMD_PLUGIN_CONFIG={}\nexec {}\n",
            sh_quote(&bad_model_cfg.display().to_string()),
            sh_quote(bin),
        ),
    );
    let bad_model_plugin = Plugin::describe(&bad_model_wrapper, limits()).unwrap();
    assert!(
        bad_model_plugin
            .call_with(
                Task::Judge {
                    repo: "acme/widget".into(),
                    pr: 42,
                    head: head.clone(),
                    against: "criteria".into(),
                    author: author.clone(),
                    reviewers: vec![],
                    why: vec![Trigger::Asked],
                    context: digest.clone(),
                },
                Some(Choice {
                    engine: "conary-cmd".into(),
                    model: Some("ref-model".into()),
                    effort: Some("fast".into()),
                }),
                Context::Fresh,
                None,
            )
            .is_err()
    );

    // A wrapped command returning the wrong kind or exiting non-zero must fail closed.
    let wrong_kind_script = write_executable(
        dir.path(),
        "wrong-kind.sh",
        "#!/bin/sh\nprintf '{\"kind\":\"review\",\"findings\":[]}\\n'\n",
    );
    let wrong_kind_wrapper = write_executable(
        dir.path(),
        "wrong-kind-wrapper.sh",
        &format!(
            "#!/bin/sh\nexport CONARY_CMD_JUDGE={}\nexec {}\n",
            sh_quote(&wrong_kind_script.display().to_string()),
            sh_quote(bin),
        ),
    );
    let wrong_kind_plugin = Plugin::describe(&wrong_kind_wrapper, limits()).unwrap();
    assert!(
        wrong_kind_plugin
            .call(Task::Judge {
                repo: "acme/widget".into(),
                pr: 42,
                head: head.clone(),
                against: "criteria".into(),
                author: author.clone(),
                reviewers: vec![],
                why: vec![Trigger::Asked],
                context: digest.clone(),
            })
            .is_err()
    );

    // Unconfigured conary-cmd-plugin fails closed on a real repository.
    let unconfigured = Plugin::describe(Path::new(bin), limits()).unwrap();
    assert_eq!(
        unconfigured.kinds(),
        &[Kind::Review, Kind::Fix, Kind::Judge]
    );
    assert!(
        unconfigured
            .call(Task::Judge {
                repo: "acme/widget".into(),
                pr: 42,
                head,
                against: "criteria".into(),
                author,
                reviewers: vec![],
                why: vec![Trigger::Asked],
                context: digest,
            })
            .is_err()
    );
}

#[test]
fn proof_plugin_isolates_each_check_from_prior_check_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir(&repo_dir).unwrap();
    git(&repo_dir, &["init"]);
    git(&repo_dir, &["config", "user.name", "Test Operator"]);
    git(&repo_dir, &["config", "user.email", "test@example.invalid"]);

    std::fs::write(repo_dir.join("state.txt"), "original\n").unwrap();
    git(&repo_dir, &["add", "state.txt"]);
    git(&repo_dir, &["commit", "-m", "initial"]);
    let head = git(&repo_dir, &["rev-parse", "HEAD"]);
    let tree = git(&repo_dir, &["rev-parse", "HEAD^{tree}"]);

    let cfg_path = dir.path().join("proof.json");
    let cfg = serde_json::json!({
        "repos": {
            "acme/widget": {
                "checkout": repo_dir,
                "checks": {
                    "mutator": "printf 'mutated\\n' > state.txt && printf 'junk\\n' > leaked.txt",
                    "verifier": "[ \"$(cat state.txt)\" = \"original\" ] && [ ! -e leaked.txt ]"
                }
            }
        }
    });
    std::fs::write(&cfg_path, serde_json::to_vec(&cfg).unwrap()).unwrap();

    let bin = env!("CARGO_BIN_EXE_conary-proof-plugin");
    let wrapper = write_executable(
        dir.path(),
        "proof-isolation-wrapper.sh",
        &format!(
            "#!/bin/sh\nexport CONARY_PROOF_CONFIG={}\nexec {}\n",
            sh_quote(&cfg_path.display().to_string()),
            sh_quote(bin),
        ),
    );

    let plugin = Plugin::describe(&wrapper, limits()).unwrap();
    let response = plugin
        .call(Task::Proof {
            repo: "acme/widget".into(),
            head,
            tree,
            checks: vec!["mutator".into(), "verifier".into()],
        })
        .unwrap();
    match response.answer {
        Answer::Proof { results, .. } => {
            assert_eq!(results.len(), 2);
            let mutator = results.iter().find(|r| r.check == "mutator").unwrap();
            let verifier = results.iter().find(|r| r.check == "verifier").unwrap();
            assert!(matches!(mutator.verdict, Verdict::Pass), "{mutator:?}");
            assert!(
                matches!(verifier.verdict, Verdict::Pass),
                "second check saw mutations from first check: {verifier:?}"
            );
        }
        other => panic!("unexpected proof answer: {other:?}"),
    }

    let worktrees = git(&repo_dir, &["worktree", "list", "--porcelain"]);
    assert_eq!(
        worktrees
            .lines()
            .filter(|l| l.starts_with("worktree "))
            .count(),
        1,
        "{worktrees}"
    );
}

#[test]
fn cmd_plugin_requires_reported_model_when_models_offered_and_request_selects_none() {
    let dir = tempfile::tempdir().unwrap();
    let omit_model = write_executable(
        dir.path(),
        "omit-model.sh",
        "#!/bin/sh\nprintf '{\"verdict\":\"pass\",\"why\":\"omitted model\"}\\n'\n",
    );
    let report_second = write_executable(
        dir.path(),
        "report-second.sh",
        "#!/bin/sh\nprintf '{\"verdict\":\"pass\",\"why\":\"explicit model\",\"model\":\"second-model\"}\\n'\n",
    );

    let bin = env!("CARGO_BIN_EXE_conary-cmd-plugin");
    let make_wrapper = |name: &str, script: &Path| {
        let cfg_path = dir.path().join(format!("{name}.json"));
        std::fs::write(
            &cfg_path,
            serde_json::to_vec(&serde_json::json!({
                "models": [
                    {"id": "first-model", "efforts": ["fast"]},
                    {"id": "second-model", "efforts": ["deep"]}
                ],
                "commands": {"judge": [script]}
            }))
            .unwrap(),
        )
        .unwrap();
        write_executable(
            dir.path(),
            &format!("{name}.sh"),
            &format!(
                "#!/bin/sh\nexport CONARY_CMD_PLUGIN_CONFIG={}\nexec {}\n",
                sh_quote(&cfg_path.display().to_string()),
                sh_quote(bin),
            ),
        )
    };

    let task = Task::Judge {
        repo: "acme/widget".into(),
        pr: 42,
        head: "2".repeat(40),
        against: "criteria".into(),
        author: Identity {
            engine: "author-engine".into(),
            session: Some("author-session".into()),
        },
        reviewers: vec![],
        why: vec![Trigger::Asked],
        context: "a".repeat(64),
    };

    // Omitting `model` when models are offered and choice is None must fail
    // rather than inventing the first offered model.
    let omit_wrapper = make_wrapper("omit", &omit_model);
    let omit_plugin = Plugin::describe(&omit_wrapper, limits()).unwrap();
    assert!(
        omit_plugin.call(task.clone()).is_err(),
        "omitted model must fail when models are offered and request selects none"
    );

    // Explicitly reporting an offered model succeeds and preserves provenance.
    let explicit_wrapper = make_wrapper("explicit", &report_second);
    let explicit_plugin = Plugin::describe(&explicit_wrapper, limits()).unwrap();
    let response = explicit_plugin.call(task).unwrap();
    assert_eq!(
        response.execution.expect("v5 execution").model.as_deref(),
        Some("second-model")
    );
}

#[test]
fn proof_plugin_bounds_large_stdout_and_stderr_without_deadlock() {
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

    // Emit >2 MiB on both stdout and stderr concurrently, then fail with a known tail line.
    let noisy_cmd = "(yes stdout-noise-line-0123456789 | head -c 2200000; printf 'stdout-end\\n') & \
                     (yes stderr-noise-line-9876543210 | head -c 2200000 >&2; printf 'final-diagnostic-line\\n' >&2); \
                     wait; exit 1";
    let cfg_path = dir.path().join("proof.json");
    std::fs::write(
        &cfg_path,
        serde_json::to_vec(&serde_json::json!({
            "repos": {
                "acme/widget": {
                    "checkout": repo_dir,
                    "checks": { "noisy": noisy_cmd }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_conary-proof-plugin");
    let wrapper = write_executable(
        dir.path(),
        "proof-noisy-wrapper.sh",
        &format!(
            "#!/bin/sh\nexport CONARY_PROOF_CONFIG={}\nexec {}\n",
            sh_quote(&cfg_path.display().to_string()),
            sh_quote(bin),
        ),
    );

    let stderr_path = dir.path().join("plugin.stderr");
    let stderr_file = std::fs::File::create(&stderr_path).unwrap();
    let plugin = Plugin::describe_with_stderr(&wrapper, limits(), None, Some(stderr_file)).unwrap();
    let response = plugin
        .call(Task::Proof {
            repo: "acme/widget".into(),
            head,
            tree,
            checks: vec!["noisy".into()],
        })
        .unwrap();
    match response.answer {
        Answer::Proof { results, .. } => {
            assert_eq!(results.len(), 1);
            assert!(matches!(results[0].verdict, Verdict::Fail));
            assert!(
                results[0].why.contains("final-diagnostic-line"),
                "{}",
                results[0].why
            );
        }
        other => panic!("unexpected proof answer: {other:?}"),
    }

    let captured_stderr = std::fs::read(&stderr_path).unwrap();
    assert!(
        captured_stderr.len() <= 64 * 1024 + 512,
        "plugin stderr was not bounded: {} bytes",
        captured_stderr.len()
    );
    let stderr_text = String::from_utf8_lossy(&captured_stderr);
    assert!(
        stderr_text.contains("truncated to last"),
        "expected truncation notice in stderr"
    );
    assert!(stderr_text.contains("final-diagnostic-line"));
}

#[test]
fn cmd_plugin_rejects_oversized_wrapped_command_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let huge = write_executable(
        dir.path(),
        "huge-stdout.sh",
        "#!/bin/sh\nyes 0123456789abcdef | head -c 1200000\n",
    );
    let bin = env!("CARGO_BIN_EXE_conary-cmd-plugin");
    let wrapper = write_executable(
        dir.path(),
        "cmd-huge-wrapper.sh",
        &format!(
            "#!/bin/sh\nexport CONARY_CMD_JUDGE={}\nexec {}\n",
            sh_quote(&huge.display().to_string()),
            sh_quote(bin),
        ),
    );
    let stderr_path = dir.path().join("cmd.stderr");
    let stderr_file = std::fs::File::create(&stderr_path).unwrap();
    let plugin = Plugin::describe_with_stderr(&wrapper, limits(), None, Some(stderr_file)).unwrap();
    assert!(
        plugin
            .call(Task::Judge {
                repo: "acme/widget".into(),
                pr: 42,
                head: "2".repeat(40),
                against: "criteria".into(),
                author: Identity {
                    engine: "author-engine".into(),
                    session: Some("author-session".into()),
                },
                reviewers: vec![],
                why: vec![Trigger::Asked],
                context: "a".repeat(64),
            })
            .is_err()
    );
    let stderr_text = std::fs::read_to_string(&stderr_path).unwrap();
    assert!(stderr_text.contains("stdout exceeded"), "{stderr_text}");
}

#[test]
fn proof_plugin_advertises_network_capability_from_check_setting() {
    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_conary-proof-plugin");
    let describe_network = |name: &str, checks: serde_json::Value| -> bool {
        let cfg_path = dir.path().join(format!("{name}.json"));
        let cfg = serde_json::json!({
            "repos": {"acme/widget": {"checkout": dir.path(), "fetch": false, "checks": checks}}
        });
        std::fs::write(&cfg_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
        let wrapper = write_executable(
            dir.path(),
            &format!("{name}.sh"),
            &format!(
                "#!/bin/sh\nexport CONARY_PROOF_CONFIG={}\nexec {}\n",
                sh_quote(&cfg_path.display().to_string()),
                sh_quote(bin),
            ),
        );
        Plugin::describe(&wrapper, limits())
            .unwrap()
            .offers()
            .expect("v5 offers")
            .capabilities
            .network
    };

    assert!(!describe_network(
        "offline",
        serde_json::json!({"plain": "true", "explicit": {"command": "true", "network": false}}),
    ));
    assert!(describe_network(
        "online-check",
        serde_json::json!({"plain": "true", "online": {"command": "true", "network": true}}),
    ));
}
