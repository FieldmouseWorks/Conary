//! Configuration -> durable invocation -> negotiated plugin -> verdict provenance.
use conary_core::plugin::{Choice, Context, Identity, Limits, Plugin, Task, Trigger};
use conary_github::flow::{Config, jobs};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn fixture(mode: &str) -> (tempfile::TempDir, PathBuf, Plugin) {
    // Keep aliases on the executable's filesystem: /tmp may be another mount.
    let dir = tempfile::tempdir_in(
        Path::new(env!("CARGO_BIN_EXE_conary-execution-test-plugin"))
            .parent()
            .unwrap(),
    )
    .unwrap();
    let path = dir.path().join(mode);
    std::fs::hard_link(env!("CARGO_BIN_EXE_conary-execution-test-plugin"), &path).unwrap();
    let plugin = Plugin::describe(
        &path,
        Limits {
            deadline: Duration::from_secs(10),
            response_bytes: 65_536,
        },
    )
    .unwrap();
    (dir, path, plugin)
}

fn judge() -> Task {
    Task::Judge {
        repo: "fixture/repo".into(),
        pr: 1,
        head: "1".repeat(40),
        against: "criteria".into(),
        author: Identity {
            engine: "configured-engine".into(),
            session: Some("writer-session".into()),
        },
        reviewers: vec![Identity {
            engine: "another-engine".into(),
            session: Some("reviewer-session".into()),
        }],
        why: vec![Trigger::Asked],
        context: "a".repeat(64),
    }
}

fn choice() -> Choice {
    Choice {
        engine: "configured-engine".into(),
        model: Some("fixture-model".into()),
        effort: Some("deliberate".into()),
    }
}

fn worker(path: &Path, config: &Config, task: Task) -> jobs::Completion {
    let invocation = path.with_extension("request");
    std::fs::write(
        &invocation,
        serde_json::to_vec(&jobs::Invocation {
            executable: path.into(),
            choice: config
                .execution
                .get(&conary_core::plugin::Kind::Judge)
                .cloned(),
            task,
            deadline: jobs::now() + 20,
            response_bytes: 65_536,
        })
        .unwrap(),
    )
    .unwrap();
    jobs::worker(&invocation).unwrap();
    serde_json::from_slice(&std::fs::read(invocation.with_extension("answer")).unwrap()).unwrap()
}

#[test]
fn configured_engine_model_effort_reach_judge_and_persist_with_verdict() {
    for (engine, model, effort, mode) in [
        ("configured-engine", "fixture-model", "deliberate", "normal"),
        ("other-engine", "alternate-model", "quick", "other-engine"),
    ] {
        let (_dir, path, _) = fixture(mode);
        // The same JSON interface the CLI and conaryd read; no engine default in code.
        let config: Config = serde_json::from_value(serde_json::json!({
            "execution": { "judge": { "engine":engine, "model":model, "effort":effort } }
        }))
        .unwrap();
        let response = worker(&path, &config, judge()).result.unwrap().unwrap();
        assert_eq!(response.by.engine, engine);
        let actual = response.execution.unwrap();
        assert_eq!(actual.model.as_deref(), Some(model));
        assert_eq!(actual.effort.as_deref(), Some(effort));
        assert_eq!(actual.context, Context::Fresh);
        assert!(matches!(
            response.answer,
            conary_core::plugin::Answer::Judge { .. }
        ));
    }
}

#[test]
fn judge_rejects_foreign_writer_and_reviewer_continuations_and_all_forks() {
    let (_dir, _path, plugin) = fixture("normal");
    for session in ["writer-session", "reviewer-session", "unknown-session"] {
        for context in [
            Context::Continue {
                session: session.into(),
            },
            Context::Fork {
                session: session.into(),
            },
        ] {
            let error = plugin
                .call_with(judge(), Some(choice()), context, None)
                .unwrap_err();
            assert!(error.0.contains("judge cannot"), "{error}");
        }
    }
}

#[test]
fn judge_can_continue_only_its_own_validated_session_in_the_same_scope() {
    let (_dir, _path, plugin) = fixture("normal");
    let response = plugin
        .call_with(judge(), Some(choice()), Context::Fresh, None)
        .unwrap();
    let context = Context::Continue {
        session: response.by.session.unwrap(),
    };
    assert!(
        plugin
            .call_with(judge(), Some(choice()), context.clone(), None)
            .is_ok()
    );
    let mut other_scope = judge();
    if let Task::Judge { head, .. } = &mut other_scope {
        *head = "2".repeat(40);
    }
    assert!(
        plugin
            .call_with(other_scope, Some(choice()), context.clone(), None)
            .is_err()
    );
    // A separate job's handle cannot import even another judge's session.
    let (_other_dir, _other_path, other) = fixture("normal");
    assert!(
        other
            .call_with(judge(), Some(choice()), context, None)
            .is_err()
    );
    assert!(
        plugin
            .call(judge())
            .unwrap_err()
            .0
            .contains("initial judge reused")
    );
}

#[test]
fn judge_rejects_disguised_foreign_sessions_and_execution_changes() {
    for (mode, reason) in [
        ("writer", "author cannot grade"),
        ("reviewer", "writer or reviewer session"),
        ("hidden-fork", "actual execution differs"),
        ("wrong-model", "actual execution differs"),
        ("no-provenance", "did not report actual execution"),
    ] {
        let (_dir, _path, plugin) = fixture(mode);
        let error = plugin
            .call_with(judge(), Some(choice()), Context::Fresh, None)
            .unwrap_err();
        assert!(error.0.contains(reason), "{mode}: {error}");
    }
}

#[test]
fn execution_choices_are_checked_for_review_and_fix_too() {
    let (_dir, _path, plugin) = fixture("normal");
    for task in [
        Task::Review {
            repo: "fixture/repo".into(),
            pr: 1,
            base: "2".repeat(40),
            head: "1".repeat(40),
            author: Identity {
                engine: "other".into(),
                session: Some("writer".into()),
            },
        },
        Task::Fix {
            repo: "fixture/repo".into(),
            pr: 1,
            head: "1".repeat(40),
            problems: vec![],
        },
        judge(),
    ] {
        let response = plugin
            .call_with(task.clone(), Some(choice()), Context::Fresh, None)
            .unwrap();
        assert_eq!(response.execution.unwrap().model, choice().model);
        let mut invalid = choice();
        invalid.engine = "unconfigured-engine".into();
        assert!(
            plugin
                .call_with(task.clone(), Some(invalid), Context::Fresh, None)
                .unwrap_err()
                .0
                .contains("choice is not offered")
        );
        let mut invalid = choice();
        invalid.effort = Some("unoffered".into());
        assert!(
            plugin
                .call_with(task, Some(invalid), Context::Fresh, None)
                .is_err()
        );
    }
}

#[test]
fn fresh_same_engine_judge_does_not_need_an_author_session_from_untrusted_trailers() {
    let (_dir, _path, plugin) = fixture("normal");
    let mut task = judge();
    if let Task::Judge { author, .. } = &mut task {
        author.session = None;
    }
    assert!(plugin.call(task).is_ok());
}

#[test]
fn legacy_judges_cannot_silently_ignore_the_session_boundary() {
    let (_dir, _path, plugin) = fixture("legacy");
    assert!(
        plugin
            .call(judge())
            .unwrap_err()
            .0
            .contains("need conary-plugin v3")
    );
}

#[test]
fn execution_configuration_rejects_unknown_kinds() {
    assert!(
        serde_json::from_value::<Config>(serde_json::json!({
            "execution": {"judeg": {"engine":"fixture", "model":null, "effort":null}}
        }))
        .is_err()
    );
}

#[test]
fn conformance_separates_optional_nonjudge_sessions() {
    use conary_core::plugin::Kind;
    for mode in ["optional-fix", "optional-review", "no-session-nonjudge"] {
        let (_dir, _path, plugin) = fixture(mode);
        assert_eq!(
            plugin.check().unwrap(),
            vec![Kind::Review, Kind::Fix, Kind::Judge, Kind::Job],
            "{mode}"
        );
    }
}

#[test]
fn conformance_preserves_known_session_exclusions_across_handles() {
    for mode in ["conformance-review-shared", "conformance-fix-shared"] {
        let (_dir, _path, plugin) = fixture(mode);
        let error = plugin.check().unwrap_err();
        assert!(error.0.contains("observed"), "{mode}: {error}");
    }
}

#[test]
fn conformance_does_not_reactivate_the_callers_retired_handle() {
    let (_dir, _path, plugin) = fixture("no-session-nonjudge");
    plugin.call(nonjudges()[0].clone()).unwrap();
    assert!(plugin.call(judge()).is_err());
    assert!(plugin.check().is_ok());
    assert!(plugin.call(judge()).is_err());
}

#[test]
fn conformance_keeps_validation_and_fixture_semantics() {
    for (mode, why) in [
        ("legacy", "need conary-plugin v3"),
        ("no-provenance", "did not report actual execution"),
        ("no-session-judge", "judge needs a session"),
        ("conformance-author", "author cannot grade"),
        (
            "conformance-wrong-fix",
            "does not satisfy conformance fixture",
        ),
    ] {
        let (_dir, _path, plugin) = fixture(mode);
        let error = plugin.check().unwrap_err();
        assert!(error.0.contains(why), "{mode}: {error}");
    }
}

fn nonjudges() -> [Task; 3] {
    [
        Task::Fix {
            repo: "fixture/repo".into(),
            pr: 1,
            head: "1".repeat(40),
            problems: vec![],
        },
        Task::Review {
            repo: "fixture/repo".into(),
            pr: 1,
            base: "2".repeat(40),
            head: "1".repeat(40),
            author: Identity {
                engine: "source-engine".into(),
                session: Some("source-session".into()),
            },
        },
        Task::Job {
            repo: "fixture/repo".into(),
            workdir: ".".into(),
            prompt: "fixture work".into(),
            model: None,
            effort: None,
        },
    ]
}

#[test]
fn nonjudge_context_cannot_reuse_a_judge_session() {
    for task in nonjudges() {
        let (_dir, _path, plugin) = fixture("normal");
        let response = plugin.call(judge()).unwrap();
        let session = response.by.session.unwrap();
        for context in [
            Context::Continue {
                session: session.clone(),
            },
            Context::Fork {
                session: session.clone(),
            },
        ] {
            assert!(
                plugin
                    .call_with(task.clone(), Some(choice()), context, None)
                    .is_err(),
                "nonjudge resumed the judge"
            );
        }
        // Rejected before execution: its own continuation is still independent.
        assert!(
            plugin
                .call_with(judge(), Some(choice()), Context::Continue { session }, None)
                .is_ok()
        );
    }
}

#[test]
fn fresh_judges_reject_prior_nonjudge_sessions_even_after_invalid_answers() {
    for mode in ["shared", "invalid-nonjudge", "no-provenance-nonjudge"] {
        for task in nonjudges() {
            let (_dir, _path, plugin) = fixture(mode);
            let result = plugin.call(task);
            assert_eq!(result.is_ok(), mode == "shared");
            assert!(
                plugin.call(judge()).is_err(),
                "{mode}: accepted a nonjudge session as fresh judge"
            );
        }
    }
}

#[test]
fn failed_unidentified_nonjudge_calls_invalidate_judging_on_the_handle() {
    for mode in [
        "exit-nonjudge",
        "no-session-nonjudge",
        "blank-session-nonjudge",
    ] {
        for task in nonjudges() {
            for continued in [false, true] {
                let (_dir, _path, plugin) = fixture(mode);
                let context = if continued {
                    Context::Continue {
                        session: plugin.call(judge()).unwrap().by.session.unwrap(),
                    }
                } else {
                    Context::Fresh
                };
                let result = plugin.call(task.clone());
                assert_eq!(result.is_ok(), mode == "no-session-nonjudge");
                assert!(
                    plugin
                        .call_with(judge(), Some(choice()), context, None)
                        .is_err(),
                    "{mode}: unidentified nonjudge work preserved judging eligibility"
                );
            }
        }
    }
}

#[test]
fn rejected_nonjudge_context_still_invalidates_its_observed_source_session() {
    for task in nonjudges() {
        let (_dir, _path, plugin) = fixture("fork-nonjudge");
        let session = plugin.call(judge()).unwrap().by.session.unwrap();
        assert!(plugin.call(task).is_err());
        assert!(
            plugin
                .call_with(judge(), Some(choice()), Context::Continue { session }, None)
                .is_err(),
            "rejected nonjudge answer preserved its source judge session"
        );
    }
}

#[test]
fn concurrent_nonjudge_execution_cannot_leave_an_eligible_judge_continuation() {
    for mode in ["concurrent", "concurrent-failure"] {
        for task in nonjudges() {
            let (dir, _path, plugin) = fixture(mode);
            let session = plugin.call(judge()).unwrap().by.session.unwrap();
            let plugin = &plugin;
            std::thread::scope(|scope| {
                let nonjudge = scope.spawn(|| plugin.call(task));
                let started = std::time::Instant::now();
                while !dir.path().join("nonjudge-started").exists() {
                    assert!(
                        started.elapsed() < Duration::from_secs(5),
                        "fixture never started"
                    );
                    std::thread::sleep(Duration::from_millis(2));
                }
                let (send, receive) = std::sync::mpsc::channel();
                scope.spawn(move || {
                    send.send(plugin.call_with(
                        judge(),
                        Some(choice()),
                        Context::Continue { session },
                        None,
                    ))
                    .unwrap()
                });
                let early = receive.recv_timeout(Duration::from_millis(100)).ok();
                std::fs::write(dir.path().join("release-nonjudge"), b"released").unwrap();
                assert_eq!(nonjudge.join().unwrap().is_ok(), mode == "concurrent");
                let result =
                    early.unwrap_or_else(|| receive.recv_timeout(Duration::from_secs(10)).unwrap());
                assert!(
                    result.is_err(),
                    "concurrent nonjudge work preserved judging eligibility"
                );
            });
        }
    }
}

#[test]
fn a_saved_judge_invocation_with_an_unknown_reason_never_runs() {
    let (_dir, path, _) = fixture("normal");
    let invocation = path.with_extension("request");
    let mut saved = serde_json::to_value(jobs::Invocation {
        executable: path.clone(),
        choice: None,
        task: judge(),
        deadline: jobs::now() + 20,
        response_bytes: 65_536,
    })
    .unwrap();
    saved["task"]["why"] = serde_json::json!(["vibes"]);
    std::fs::write(&invocation, saved.to_string()).unwrap();
    let error = jobs::worker(&invocation).unwrap_err();
    assert!(error.to_string().contains("unknown variant"), "{error}");
    assert!(!invocation.with_extension("answer").exists());
}

#[test]
fn worker_excludes_machine_slot_wait_from_deadline_and_records_waited() {
    use conary_core::plugin::{Answer, CONTRACT, WAITING_ENV};
    use conary_github::flow::{Job, JobState, Recipe, Revision};
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("proof-wait-plugin");
    let head = "2".repeat(40);
    let tree = "1".repeat(40);
    let describe = format!(
        r#"{{"contract":"conary-plugin v1","by":{{"engine":"wait-proof","session":null}},"kind":"describe","versions":["{CONTRACT}"],"kinds":["proof"],"v2_kinds":[],"v4_kinds":[],"models":[],"capabilities":{{"sandbox":"none","network":false,"devices":[],"mcp":false}},"meters":[]}}"#
    );
    let proof = format!(
        r#"{{"contract":"{CONTRACT}","by":{{"engine":"wait-proof","session":null}},"execution":{{"model":null,"effort":null,"context":{{"kind":"fresh"}}}},"kind":"proof","head":"{head}","results":[{{"check":"machine","verdict":"pass","why":"ok"}}]}}"#
    );
    // Waits 3.2s for a slot while the active deadline is 2s, then passes.
    let script = format!(
        "#!/bin/sh\nreq=$(cat)\ncase \"$req\" in\n  *'\"kind\":\"describe\"'*)\n    printf '%s\\n' '{describe}'\n    exit 0\n    ;;\nesac\ntouch \"${WAITING_ENV}\"\nsleep 3.2\nrm -f \"${WAITING_ENV}\"\nprintf '%s\\n' '{proof}'\n"
    );
    let wrote = Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"printf %s "$1" > "$0" && chmod 755 "$0""#)
        .arg(&plugin)
        .arg(&script)
        .status()
        .unwrap();
    assert!(wrote.success());

    let started = jobs::now();
    let deadline = started + 2;
    let path = dir.path().join("3-1.job");
    std::fs::write(
        &path,
        serde_json::to_vec(&jobs::Invocation {
            executable: plugin,
            choice: None,
            task: Task::Proof {
                repo: "owner/repo".into(),
                head: head.clone(),
                tree: tree.clone(),
                checks: vec!["machine".into()],
            },
            deadline,
            response_bytes: 65_536,
        })
        .unwrap(),
    )
    .unwrap();
    jobs::worker(&path).unwrap();

    let work = jobs::Work {
        purpose: jobs::Purpose::Proof,
        job: Job {
            id: "3-1".into(),
            revision: Revision {
                head,
                base: "main".into(),
                description: String::new(),
            },
            state: JobState::Running,
            started,
            repeated: false,
        },
        path: path.clone(),
        deadline,
        posted: false,
        recipes: [("machine".to_string(), Recipe::Run(vec!["check".into()]))].into(),
        tree: Some(tree),
        slotless: false,
        sized: None,
        handed: vec![],
        sent: Default::default(),
    };
    let completion = jobs::completion(&work, jobs::now()).unwrap();
    assert!(
        matches!(
            &completion.result,
            Some(Ok(r)) if matches!(r.answer, Answer::Proof { .. })
        ),
        "{completion:?}"
    );
    let wait: jobs::Wait =
        serde_json::from_slice(&std::fs::read(path.with_extension("wait")).unwrap()).unwrap();
    assert!(wait.waited >= 4, "fractional 3.2s wait rounds up: {wait:?}");
    assert_eq!(wait.waiting_since, None);
    assert!(completion.waited >= 3, "{completion:?}");
    assert!(
        completion
            .at
            .saturating_sub(started)
            .saturating_sub(completion.waited)
            <= 1,
        "{completion:?}"
    );
    assert!(!path.with_extension("waiting").exists());
}

#[test]
fn non_timeout_error_after_fractional_wait_is_not_a_deadline_hit() {
    use conary_core::plugin::{CONTRACT, WAITING_ENV};
    use conary_github::flow::{Job, JobState, Recipe, Revision};
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("proof-fail-after-wait");
    let head = "2".repeat(40);
    let tree = "1".repeat(40);
    let describe = format!(
        r#"{{"contract":"conary-plugin v1","by":{{"engine":"wait-proof","session":null}},"kind":"describe","versions":["{CONTRACT}"],"kinds":["proof"],"v2_kinds":[],"v4_kinds":[],"models":[],"capabilities":{{"sandbox":"none","network":false,"devices":[],"mcp":false}},"meters":[]}}"#
    );
    // Waits 1.6s (fractional) then exits nonzero after 0.8s active (always
    // inside the 2s deadline even across a Unix-second boundary).
    let script = format!(
        "#!/bin/sh\nreq=$(cat)\ncase \"$req\" in\n  *'\"kind\":\"describe\"'*)\n    printf '%s\\n' '{describe}'\n    exit 0\n    ;;\nesac\ntouch \"${WAITING_ENV}\"\nsleep 1.6\nrm -f \"${WAITING_ENV}\"\nsleep 0.8\nexit 1\n"
    );
    let wrote = Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"printf %s "$1" > "$0" && chmod 755 "$0""#)
        .arg(&plugin)
        .arg(&script)
        .status()
        .unwrap();
    assert!(wrote.success());

    let started = jobs::now();
    let deadline = started + 2;
    let path = dir.path().join("3-2.job");
    std::fs::write(
        &path,
        serde_json::to_vec(&jobs::Invocation {
            executable: plugin,
            choice: None,
            task: Task::Proof {
                repo: "owner/repo".into(),
                head: head.clone(),
                tree: tree.clone(),
                checks: vec!["machine".into()],
            },
            deadline,
            response_bytes: 65_536,
        })
        .unwrap(),
    )
    .unwrap();
    jobs::worker(&path).unwrap();

    let work = jobs::Work {
        purpose: jobs::Purpose::Proof,
        job: Job {
            id: "3-2".into(),
            revision: Revision {
                head,
                base: "main".into(),
                description: String::new(),
            },
            state: JobState::Running,
            started,
            repeated: false,
        },
        path: path.clone(),
        deadline,
        posted: false,
        recipes: [("machine".to_string(), Recipe::Run(vec!["check".into()]))].into(),
        tree: Some(tree),
        slotless: false,
        sized: None,
        handed: vec![],
        sent: Default::default(),
    };
    let completion = jobs::completion(&work, jobs::now()).unwrap();
    assert!(
        matches!(&completion.result, Some(Err(why)) if why.contains("exited unsuccessfully")),
        "{completion:?}"
    );
    assert!(completion.waited >= 2, "{completion:?}");
    assert!(
        !work.reached_deadline(&completion),
        "early non-timeout error must not count as a deadline hit: {completion:?}"
    );
}

#[test]
fn wait_state_persistence_failure_aborts_worker_without_deadline_hit() {
    use conary_core::plugin::{CONTRACT, WAITING_ENV};
    use conary_github::flow::{Job, JobState, Recipe, Revision};
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("proof-wait-persist-fail");
    let head = "2".repeat(40);
    let tree = "1".repeat(40);
    let describe = format!(
        r#"{{"contract":"conary-plugin v1","by":{{"engine":"wait-proof","session":null}},"kind":"describe","versions":["{CONTRACT}"],"kinds":["proof"],"v2_kinds":[],"v4_kinds":[],"models":[],"capabilities":{{"sandbox":"none","network":false,"devices":[],"mcp":false}},"meters":[]}}"#
    );
    let script = format!(
        "#!/bin/sh\nreq=$(cat)\ncase \"$req\" in\n  *'\"kind\":\"describe\"'*)\n    printf '%s\\n' '{describe}'\n    exit 0\n    ;;\nesac\ntouch \"${WAITING_ENV}\"\nsleep 5\n"
    );
    let wrote = Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"printf %s "$1" > "$0" && chmod 755 "$0""#)
        .arg(&plugin)
        .arg(&script)
        .status()
        .unwrap();
    assert!(wrote.success());

    let started = jobs::now();
    let deadline = started + 10;
    let path = dir.path().join("3-3.job");
    // Make `<job>.wait` a directory so persisting `.wait` fails atomically.
    std::fs::create_dir(path.with_extension("wait")).unwrap();
    std::fs::write(
        &path,
        serde_json::to_vec(&jobs::Invocation {
            executable: plugin,
            choice: None,
            task: Task::Proof {
                repo: "owner/repo".into(),
                head: head.clone(),
                tree: tree.clone(),
                checks: vec!["machine".into()],
            },
            deadline,
            response_bytes: 65_536,
        })
        .unwrap(),
    )
    .unwrap();
    jobs::worker(&path).unwrap();

    let work = jobs::Work {
        purpose: jobs::Purpose::Proof,
        job: Job {
            id: "3-3".into(),
            revision: Revision {
                head,
                base: "main".into(),
                description: String::new(),
            },
            state: JobState::Running,
            started,
            repeated: false,
        },
        path: path.clone(),
        deadline,
        posted: false,
        recipes: [("machine".to_string(), Recipe::Run(vec!["check".into()]))].into(),
        tree: Some(tree),
        slotless: false,
        sized: None,
        handed: vec![],
        sent: Default::default(),
    };
    let completion = jobs::completion(&work, jobs::now()).unwrap();
    assert!(
        matches!(&completion.result, Some(Err(why)) if why.contains("failed to persist wait state")),
        "{completion:?}"
    );
    assert!(!work.reached_deadline(&completion), "{completion:?}");
    assert!(!path.with_extension("waiting").exists());
}
