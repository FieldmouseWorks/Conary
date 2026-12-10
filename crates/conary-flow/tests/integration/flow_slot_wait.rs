//! A real flow worker running a proof plugin that reports waiting for a
//! machine slot (`CONARY_PLUGIN_WAITING`): the wait is kept off its deadline
//! and its timing, up to the cap the invocation carries, and no further.
use conary_core::plugin::{Answer, CONTRACT, EXCEEDED_WAIT, Task, WAITING_ENV};
use conary_flow::flow::{Job, JobState, Recipe, Revision, jobs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const HEAD: &str = "2222222222222222222222222222222222222222";
const TREE: &str = "1111111111111111111111111111111111111111";

/// A proof plugin that runs `body` (sh) for its work, then passes.
fn plugin(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let describe = format!(
        r#"{{"contract":"conary-plugin v1","by":{{"engine":"wait-proof","session":null}},"kind":"describe","versions":["{CONTRACT}"],"kinds":["proof"],"v2_kinds":[],"v4_kinds":[],"models":[],"capabilities":{{"sandbox":"none","network":false,"devices":[],"mcp":false}},"meters":[]}}"#
    );
    let proof = format!(
        r#"{{"contract":"{CONTRACT}","by":{{"engine":"wait-proof","session":null}},"execution":{{"model":null,"effort":null,"context":{{"kind":"fresh"}}}},"kind":"proof","head":"{HEAD}","results":[{{"check":"machine","verdict":"pass","why":"ok"}}]}}"#
    );
    let script = format!(
        "#!/bin/sh\nreq=$(cat)\ncase \"$req\" in\n  *'\"kind\":\"describe\"'*)\n    printf '%s\\n' '{describe}'\n    exit 0\n    ;;\nesac\n{body}\nprintf '%s\\n' '{proof}'\n"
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

/// Where the job `id` is saved in `dir`.
fn job(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.job"))
}

/// Saves job `id`'s invocation of `executable` on a proof, its deadline
/// `seconds` from now and its wait capped at `wait_cap`, runs its worker,
/// and returns the work as the flow saved it with what the flow reads of
/// its answer.
fn run(
    dir: &Path,
    executable: PathBuf,
    id: &str,
    seconds: u64,
    wait_cap: Option<u64>,
) -> (jobs::Work, jobs::Completion) {
    let started = jobs::now();
    let deadline = started + seconds;
    let path = job(dir, id);
    std::fs::write(
        &path,
        serde_json::to_vec(&jobs::Invocation {
            executable,
            choice: None,
            task: Task::Proof {
                repo: "owner/repo".into(),
                head: HEAD.into(),
                tree: TREE.into(),
                checks: vec!["machine".into()],
            },
            deadline,
            response_bytes: 65_536,
            wait_cap,
        })
        .unwrap(),
    )
    .unwrap();
    jobs::worker(&path).unwrap();
    let work = jobs::Work {
        purpose: jobs::Purpose::Proof,
        job: Job {
            id: id.into(),
            revision: Revision {
                head: HEAD.into(),
                base: "main".into(),
                description: String::new(),
            },
            state: JobState::Running,
            started,
            repeated: false,
        },
        path,
        deadline,
        posted: false,
        recipes: [("machine".to_string(), Recipe::Run(vec!["check".into()]))].into(),
        tree: Some(TREE.into()),
        slotless: false,
        sized: None,
        wait_cap,
        handed: vec![],
        sent: Default::default(),
    };
    let completion = jobs::completion(&work, jobs::now()).unwrap();
    (work, completion)
}

#[test]
fn worker_excludes_machine_slot_wait_from_deadline_and_records_waited() {
    let dir = tempfile::tempdir().unwrap();
    // Waits 4.2s for a slot while the active deadline is 3s, then passes.
    let executable = plugin(
        dir.path(),
        "proof-wait-plugin",
        &format!("touch \"${WAITING_ENV}\"\nsleep 4.2\nrm -f \"${WAITING_ENV}\""),
    );
    let (work, completion) = run(dir.path(), executable, "3-1", 3, Some(60));
    assert!(
        matches!(
            &completion.result,
            Some(Ok(r)) if matches!(r.answer, Answer::Proof { .. })
        ),
        "{completion:?}"
    );
    let wait: jobs::Wait =
        serde_json::from_slice(&std::fs::read(work.path.with_extension("wait")).unwrap()).unwrap();
    assert!(wait.waited >= 5, "fractional 4.2s wait rounds up: {wait:?}");
    assert_eq!(wait.waiting_since, None);
    assert!(completion.waited >= 4, "{completion:?}");
    assert!(
        completion.at > work.deadline,
        "wait outlived raw active deadline: {completion:?}"
    );
    assert!(
        completion.at <= work.effective_deadline(&completion),
        "active time stayed within deadline once wait is excluded: {completion:?}"
    );
    assert!(!work.reached_deadline(&completion), "{completion:?}");
    assert!(!work.path.with_extension("waiting").exists());
}

#[test]
fn non_timeout_error_after_fractional_wait_is_not_a_deadline_hit() {
    let dir = tempfile::tempdir().unwrap();
    // Waits 2.6s (fractional) then exits nonzero after 0.8s active: total wall
    // time (3.4s) always reaches or passes the raw 3s deadline so wait
    // exclusion is genuinely exercised, while active work stays well inside
    // the 3s deadline even across a Unix-second boundary.
    let executable = plugin(
        dir.path(),
        "proof-fail-after-wait",
        &format!(
            "touch \"${WAITING_ENV}\"\nsleep 2.6\nrm -f \"${WAITING_ENV}\"\nsleep 0.8\nexit 1"
        ),
    );
    let (work, completion) = run(dir.path(), executable, "3-2", 3, Some(60));
    assert!(
        matches!(&completion.result, Some(Err(why)) if why.contains("exited unsuccessfully")),
        "{completion:?}"
    );
    assert!(completion.waited >= 3, "{completion:?}");
    assert!(
        completion.at >= work.deadline,
        "total elapsed time must reach the raw deadline to exercise wait exclusion: {completion:?}"
    );
    assert!(
        !work.reached_deadline(&completion),
        "early non-timeout error must not count as a deadline hit: {completion:?}"
    );
}

#[test]
fn wait_state_persistence_failure_aborts_worker_without_deadline_hit() {
    let dir = tempfile::tempdir().unwrap();
    let executable = plugin(
        dir.path(),
        "proof-wait-persist-fail",
        &format!("touch \"${WAITING_ENV}\"\nsleep 5"),
    );
    // Make `<job>.wait` a directory so persisting `.wait` fails atomically.
    std::fs::create_dir(job(dir.path(), "3-3").with_extension("wait")).unwrap();
    let (work, completion) = run(dir.path(), executable, "3-3", 10, Some(60));
    assert!(
        matches!(&completion.result, Some(Err(why)) if why.contains("failed to persist wait state")),
        "{completion:?}"
    );
    assert!(!work.reached_deadline(&completion), "{completion:?}");
    assert!(!work.path.with_extension("waiting").exists());
}

/// Issue #679: a plugin that never removes its marker is lost when its wait
/// reaches the invocation's cap, long before the deadline it paused, and
/// that loss is a deadline reached, as any proof's past its deadline is.
#[test]
fn a_worker_still_waiting_at_its_cap_is_lost_at_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let executable = plugin(
        dir.path(),
        "proof-waits-forever",
        &format!("touch \"${WAITING_ENV}\"\nsleep 30"),
    );
    let began = Instant::now();
    let (work, completion) = run(dir.path(), executable, "3-4", 20, Some(1));
    assert!(began.elapsed() < Duration::from_secs(10), "{completion:?}");
    assert!(
        matches!(&completion.result, Some(Err(why)) if why == EXCEEDED_WAIT),
        "{completion:?}"
    );
    assert!(completion.waited >= 1, "{completion:?}");
    assert!(completion.at < work.deadline, "{completion:?}");
    assert_eq!(work.effective_deadline(&completion), completion.at);
    assert!(work.reached_deadline(&completion), "{completion:?}");
    assert!(!work.path.with_extension("waiting").exists());
}

/// A plugin that never creates its marker runs exactly as before, even
/// under a cap of nothing: no wait is saved or counted.
#[test]
fn a_worker_that_never_waits_is_untouched_by_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let executable = plugin(dir.path(), "proof-no-wait", "sleep 0.2");
    let (work, completion) = run(dir.path(), executable, "3-5", 10, Some(0));
    assert!(
        matches!(&completion.result, Some(Ok(r)) if matches!(r.answer, Answer::Proof { .. })),
        "{completion:?}"
    );
    assert_eq!(completion.waited, 0, "{completion:?}");
    assert!(!work.path.with_extension("wait").exists());
}

/// Work offered no wait gets no marker: the variable never reaches it.
#[test]
fn a_worker_without_a_cap_offers_no_marker() {
    let dir = tempfile::tempdir().unwrap();
    let executable = plugin(
        dir.path(),
        "proof-no-cap",
        &format!("if [ -n \"${{{WAITING_ENV}:-}}\" ]; then exit 9; fi"),
    );
    let (_, completion) = run(dir.path(), executable, "3-6", 10, None);
    assert!(matches!(&completion.result, Some(Ok(_))), "{completion:?}");
}
