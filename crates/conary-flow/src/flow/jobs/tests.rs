use super::*;

#[test]
fn fractional_slot_wait_rounds_up_for_live_deadlines() {
    assert_eq!(ceil_secs(Duration::ZERO), 0);
    assert_eq!(ceil_secs(Duration::from_secs(2)), 2);
    assert_eq!(ceil_secs(Duration::from_millis(1_900)), 2);
    assert_eq!(ceil_secs(Duration::from_millis(1)), 1);

    // Passing near a deadline after a 1.9s wait uses at most ceil (2s).
    assert_eq!(
        completion_timing(Duration::from_millis(1_900), 102, 100, 10_800, Outcome::Ok),
        (102, 2)
    );
    assert_eq!(
        completion_timing(Duration::from_millis(1_900), 101, 100, 10_800, Outcome::Ok),
        (101, 1)
    );
    // A non-timeout error before the active deadline preserves ceil (2s)
    // and stays strictly below `deadline + waited`, never counting as a
    // deadline hit.
    assert_eq!(
        completion_timing(
            Duration::from_millis(1_900),
            101,
            100,
            10_800,
            Outcome::Failed
        ),
        (101, 2)
    );
    assert_eq!(
        completion_timing(
            Duration::from_millis(1_900),
            102,
            100,
            10_800,
            Outcome::Failed
        ),
        (101, 2)
    );
    // An actual timeout keeps `at >= deadline + waited`.
    assert_eq!(
        completion_timing(
            Duration::from_millis(1_900),
            101,
            100,
            10_800,
            Outcome::TimedOut
        ),
        (101, 1)
    );
    assert_eq!(
        completion_timing(
            Duration::from_millis(1_900),
            102,
            100,
            10_800,
            Outcome::TimedOut
        ),
        (102, 2)
    );
    assert_eq!(
        completion_timing(Duration::ZERO, 101, 100, 10_800, Outcome::Ok),
        (101, 0)
    );
    // A non-timeout error whose wait rounds up onto the cap never reads
    // as a wait that ran out.
    assert_eq!(
        completion_timing(Duration::from_millis(9_500), 101, 100, 10, Outcome::Failed),
        (101, 9)
    );
    // A wait that ran out counts its whole cap.
    assert_eq!(
        completion_timing(Duration::from_secs(10), 60, 100, 10, Outcome::WaitRanOut),
        (60, 10)
    );
}

fn work(deadline: u64, wait_cap: Option<u64>) -> Work {
    Work {
        purpose: Purpose::Proof,
        job: Job {
            id: "3-1".into(),
            revision: Revision {
                head: "h".into(),
                base: "b".into(),
                description: String::new(),
            },
            state: JobState::Running,
            started: 0,
            repeated: false,
        },
        path: "3-1.job".into(),
        deadline,
        posted: false,
        recipes: Default::default(),
        tree: None,
        slotless: false,
        sized: None,
        wait_cap,
        handed: Vec::new(),
        sent: Default::default(),
    }
}

/// Issue #679: waiting pauses the deadline only until the wait reaches
/// its cap, read late by the flow's rounding; running, the deadline is
/// moved out by what was waited; work offered no wait never pauses.
#[test]
fn work_runs_out_at_its_deadline_or_its_wait_cap() {
    let capped = work(1_200, Some(10_800));
    let waiting = |waited, since| Wait {
        waited,
        waiting_since: Some(since),
    };
    assert_eq!(
        capped.runs_out(&waiting(0, 0)),
        (10_800 + WAIT_ROUNDING, 10_800)
    );
    assert_eq!(
        capped.runs_out(&waiting(2_000, 3_000)),
        (3_000 + 8_800 + WAIT_ROUNDING, 10_800)
    );
    let ran = Wait {
        waited: 2_000,
        waiting_since: None,
    };
    assert_eq!(capped.runs_out(&ran), (3_200, 2_000));
    // A wait begun past the deadline never pauses it.
    assert_eq!(capped.runs_out(&waiting(0, 1_200)), (1_200, 0));
    assert_eq!(work(1_200, None).runs_out(&waiting(0, 0)), (1_200, 0));

    // Lost at the cap, it reached its deadline then; an ordinary
    // failure with less wait didn't.
    let lost = Completion {
        at: 10_802,
        waited: 10_800,
        result: Some(Err("lost".into())),
    };
    assert_eq!(capped.effective_deadline(&lost), 10_802);
    assert!(capped.reached_deadline(&lost));
    let failed = Completion {
        at: 3_000,
        waited: 2_000,
        result: Some(Err("failed".into())),
    };
    assert_eq!(capped.effective_deadline(&failed), 3_200);
    assert!(!capped.reached_deadline(&failed));
    // Work saved before the cap never reads a failure as one.
    let old = Completion {
        at: 600,
        waited: 0,
        result: Some(Err("failed".into())),
    };
    assert!(!work(1_200, None).reached_deadline(&old));
}

#[test]
fn running_lock_refuses_symlinks_and_enforces_private_mode() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let job = dir.path().join("1-1.job");
    let file = running_create(&job).unwrap();
    let running = job.with_extension("running");
    let mode = std::fs::symlink_metadata(&running)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    drop(file);

    let sym_job = dir.path().join("2-1.job");
    let target = dir.path().join("outside");
    std::os::unix::fs::symlink(&target, sym_job.with_extension("running")).unwrap();
    assert!(running_create(&sym_job).is_err());
    assert!(!target.exists(), "running_create followed symlink");
}
