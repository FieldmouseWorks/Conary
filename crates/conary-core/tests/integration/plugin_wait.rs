//! A plugin reporting a machine-slot wait via `CONARY_PLUGIN_WAITING` pauses
//! its deadline clock while waiting, while still honoring cancellation and its
//! active deadline once running, and ending it once its wait reaches its cap.
use conary_core::plugin::{
    Answer, CONTRACT, Context, EXCEEDED_WAIT, Failure, Limits, Plugin, Task, WAITING_ENV, WaitWatch,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn write_plugin(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let head = "2".repeat(40);
    let describe = format!(
        r#"{{"contract":"conary-plugin v1","by":{{"engine":"wait-test","session":null}},"kind":"describe","versions":["{CONTRACT}"],"kinds":["proof"],"v2_kinds":[],"v4_kinds":[],"models":[],"capabilities":{{"sandbox":"none","network":false,"devices":[],"mcp":false}},"meters":[]}}"#
    );
    let proof = format!(
        r#"{{"contract":"{CONTRACT}","by":{{"engine":"wait-test","session":null}},"execution":{{"model":null,"effort":null,"context":{{"kind":"fresh"}}}},"kind":"proof","head":"{head}","results":[{{"check":"machine","verdict":"pass","why":"ok"}}]}}"#
    );
    let script = format!(
        "#!/bin/sh\nreq=$(cat)\ncase \"$req\" in\n  *'\"kind\":\"describe\"'*)\n    if [ -n \"${{{WAITING_ENV}:-}}\" ]; then exit 9; fi\n    printf '%s\\n' '{describe}'\n    exit 0\n    ;;\nesac\n{body}\nprintf '%s\\n' '{proof}'\n"
    );
    // Written by a child so no writable fd is open for a parallel spawn (ETXTBSY).
    let wrote = Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"printf %s "$1" > "$0" && chmod 755 "$0""#)
        .arg(&path)
        .arg(&script)
        .status()
        .unwrap();
    assert!(wrote.success());
    path
}

fn proof_task() -> Task {
    Task::Proof {
        repo: "owner/repo".into(),
        head: "2".repeat(40),
        tree: "1".repeat(40),
        checks: vec!["machine".into()],
    }
}

#[test]
fn a_waiting_plugin_outlives_its_deadline_and_reports_waited_time() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_path = write_plugin(
        dir.path(),
        "wait-pass",
        &format!(
            r#": "${{{WAITING_ENV}:?missing}}"
touch "${WAITING_ENV}"
sleep 0.6
rm -f "${WAITING_ENV}"
sleep 0.05"#
        ),
    );
    let plugin = Plugin::describe(
        &plugin_path,
        Limits {
            deadline: Duration::from_secs(5),
            response_bytes: 65_536,
        },
    )
    .unwrap()
    .with_deadline(Duration::from_millis(300));
    let marker = dir.path().join("job.waiting");
    let mut events = Vec::new();
    let mut on_change = |waiting: bool, waited: Duration| {
        events.push((waiting, waited));
        Ok(())
    };
    let mut watch = WaitWatch {
        marker: &marker,
        cap: Duration::from_secs(60),
        on_change: &mut on_change,
    };
    let response = plugin
        .call_watched(proof_task(), None, Context::Fresh, None, Some(&mut watch))
        .expect("waiting longer than the active deadline must not time out");
    assert!(matches!(response.answer, Answer::Proof { .. }));
    assert!(!marker.exists(), "wait marker must be removed on exit");
    assert!(
        events.iter().any(|(w, _)| *w),
        "expected waiting transition: {events:?}"
    );
    let (final_waiting, final_waited) = events.last().copied().unwrap();
    assert!(!final_waiting, "{events:?}");
    assert!(
        final_waited >= Duration::from_millis(450),
        "expected >=450ms waited, got {final_waited:?}"
    );
}

#[test]
fn a_plugin_past_its_active_deadline_after_waiting_still_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_path = write_plugin(
        dir.path(),
        "wait-hang",
        &format!(
            r#"touch "${WAITING_ENV}"
sleep 0.4
rm -f "${WAITING_ENV}"
sleep 1.0"#
        ),
    );
    let plugin = Plugin::describe(
        &plugin_path,
        Limits {
            deadline: Duration::from_secs(5),
            response_bytes: 65_536,
        },
    )
    .unwrap()
    .with_deadline(Duration::from_millis(250));
    let marker = dir.path().join("job.waiting");
    let mut final_state = None;
    let mut on_change = |waiting: bool, waited: Duration| {
        final_state = Some((waiting, waited));
        Ok(())
    };
    let mut watch = WaitWatch {
        marker: &marker,
        cap: Duration::from_secs(60),
        on_change: &mut on_change,
    };
    let err = plugin
        .call_watched(proof_task(), None, Context::Fresh, None, Some(&mut watch))
        .unwrap_err();
    assert!(err.0.contains("exceeded deadline"), "{err}");
    assert!(!marker.exists());
    let (waiting, waited) = final_state.expect("wait transitions observed");
    assert!(!waiting);
    assert!(waited >= Duration::from_millis(300), "{waited:?}");
}

#[test]
fn cancelling_a_waiting_plugin_ends_it_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = dir.path().join("job.cancel");
    let plugin_path = write_plugin(
        dir.path(),
        "wait-cancel",
        &format!(
            r#"touch "${WAITING_ENV}"
touch '{}'
sleep 5"#,
            cancel.display()
        ),
    );
    let plugin = Plugin::describe(
        &plugin_path,
        Limits {
            deadline: Duration::from_secs(5),
            response_bytes: 65_536,
        },
    )
    .unwrap()
    .with_deadline(Duration::from_secs(10));
    let marker = dir.path().join("job.waiting");
    let mut on_change = |_: bool, _: Duration| Ok(());
    let mut watch = WaitWatch {
        marker: &marker,
        cap: Duration::from_secs(60),
        on_change: &mut on_change,
    };
    let started = Instant::now();
    let err = plugin
        .call_watched(
            proof_task(),
            None,
            Context::Fresh,
            Some(&cancel),
            Some(&mut watch),
        )
        .unwrap_err();
    assert!(err.0.contains("cancelled"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!marker.exists());
}

#[test]
fn wait_observer_failure_aborts_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_path = write_plugin(
        dir.path(),
        "wait-err",
        &format!(r#"touch "${WAITING_ENV}"; sleep 5"#),
    );
    let plugin = Plugin::describe(
        &plugin_path,
        Limits {
            deadline: Duration::from_secs(5),
            response_bytes: 65_536,
        },
    )
    .unwrap()
    .with_deadline(Duration::from_secs(10));
    let marker = dir.path().join("job.waiting");
    let mut on_change = |_: bool, _: Duration| Err(Failure("cannot persist wait".into()));
    let mut watch = WaitWatch {
        marker: &marker,
        cap: Duration::from_secs(60),
        on_change: &mut on_change,
    };
    let started = Instant::now();
    let err = plugin
        .call_watched(proof_task(), None, Context::Fresh, None, Some(&mut watch))
        .unwrap_err();
    assert!(err.0.contains("cannot persist wait"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!marker.exists());
}

/// Issue #679: the wait is free only up to its cap. A plugin that keeps its
/// marker is ended when its wait reaches the cap, however far its active
/// deadline is.
#[test]
fn a_plugin_still_waiting_at_its_cap_is_ended_there() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_path = write_plugin(
        dir.path(),
        "wait-forever",
        &format!(r#"touch "${WAITING_ENV}"; sleep 5"#),
    );
    let plugin = Plugin::describe(
        &plugin_path,
        Limits {
            deadline: Duration::from_secs(5),
            response_bytes: 65_536,
        },
    )
    .unwrap()
    .with_deadline(Duration::from_secs(10));
    let marker = dir.path().join("job.waiting");
    let mut events = Vec::new();
    let mut on_change = |waiting: bool, waited: Duration| {
        events.push((waiting, waited));
        Ok(())
    };
    let mut watch = WaitWatch {
        marker: &marker,
        cap: Duration::from_millis(300),
        on_change: &mut on_change,
    };
    let started = Instant::now();
    let err = plugin
        .call_watched(proof_task(), None, Context::Fresh, None, Some(&mut watch))
        .unwrap_err();
    assert_eq!(err.0, EXCEEDED_WAIT, "{err}");
    assert!(started.elapsed() < Duration::from_secs(2), "{events:?}");
    assert!(!marker.exists());
    let (waiting, waited) = events.last().copied().unwrap();
    assert!(!waiting, "{events:?}");
    assert!(waited >= Duration::from_millis(300), "{events:?}");
}

/// A plugin that never creates its marker is untouched by the cap, even a
/// cap of nothing: only a wait it reports is capped.
#[test]
fn a_plugin_that_never_waits_is_untouched_by_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_path = write_plugin(dir.path(), "no-wait", "sleep 0.2");
    let plugin = Plugin::describe(
        &plugin_path,
        Limits {
            deadline: Duration::from_secs(5),
            response_bytes: 65_536,
        },
    )
    .unwrap()
    .with_deadline(Duration::from_secs(5));
    let marker = dir.path().join("job.waiting");
    let mut events = Vec::new();
    let mut on_change = |waiting: bool, waited: Duration| {
        events.push((waiting, waited));
        Ok(())
    };
    let mut watch = WaitWatch {
        marker: &marker,
        cap: Duration::ZERO,
        on_change: &mut on_change,
    };
    let response = plugin
        .call_watched(proof_task(), None, Context::Fresh, None, Some(&mut watch))
        .unwrap();
    assert!(matches!(response.answer, Answer::Proof { .. }));
    assert!(events.is_empty(), "{events:?}");
}

#[test]
fn a_running_plugin_backs_off_instead_of_busy_polling_every_2ms() {
    use conary_core::plugin::Cancel;

    let dir = tempfile::tempdir().unwrap();
    let plugin_path = write_plugin(dir.path(), "steady", "sleep 0.5");
    let plugin = Plugin::describe(
        &plugin_path,
        Limits {
            deadline: Duration::from_secs(5),
            response_bytes: 65_536,
        },
    )
    .unwrap();
    let mut polls = 0usize;
    let mut check = || {
        polls += 1;
        false
    };
    let response = plugin
        .call_with_cancel(
            proof_task(),
            None,
            Context::Fresh,
            Some(Cancel::Check(&mut check)),
            None,
        )
        .unwrap();
    assert!(matches!(response.answer, Answer::Proof { .. }));
    // A 2 ms busy-poll loop wakes ~250 times over 500 ms; bounded backoff
    // (2 -> 4 -> 8 -> 16 -> 32 -> 64 -> 128 -> 250 ms) wakes ~10 times.
    assert!(
        polls <= 25,
        "expected bounded backoff (<=25 polls over 500ms), got {polls}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_short_wait_after_backoff_is_still_observed() {
    let dir = tempfile::tempdir().unwrap();
    // Run long enough for the poll interval to back off to 250ms before each
    // short 40ms wait: polling alone sleeps right through the marker, while an
    // event-driven watch wakes on marker creation and removal.
    let plugin_path = write_plugin(
        dir.path(),
        "short-waits",
        &format!(
            r#"sleep 0.4
touch "${WAITING_ENV}"
sleep 0.04
rm -f "${WAITING_ENV}"
sleep 0.3
touch "${WAITING_ENV}"
sleep 0.04
rm -f "${WAITING_ENV}"
sleep 0.3
touch "${WAITING_ENV}"
sleep 0.04
rm -f "${WAITING_ENV}""#
        ),
    );
    let plugin = Plugin::describe(
        &plugin_path,
        Limits {
            deadline: Duration::from_secs(5),
            response_bytes: 65_536,
        },
    )
    .unwrap()
    .with_deadline(Duration::from_secs(5));
    let marker = dir.path().join("job.waiting");
    let mut events = Vec::new();
    let mut on_change = |waiting: bool, waited: Duration| {
        events.push((waiting, waited));
        Ok(())
    };
    let mut watch = WaitWatch {
        marker: &marker,
        cap: Duration::from_secs(60),
        on_change: &mut on_change,
    };
    let response = plugin
        .call_watched(proof_task(), None, Context::Fresh, None, Some(&mut watch))
        .unwrap();
    assert!(matches!(response.answer, Answer::Proof { .. }));
    let starts = events.iter().filter(|(w, _)| *w).count();
    let (_, final_waited) = events.last().copied().unwrap_or((false, Duration::ZERO));
    assert_eq!(starts, 3, "expected all 3 short waits observed: {events:?}");
    assert!(
        final_waited >= Duration::from_millis(60),
        "expected >=60ms waited across three 40ms waits, got {final_waited:?} ({events:?})"
    );
}
