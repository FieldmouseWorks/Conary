//! `cn flow`'s cache of GitHub's answers, under `--data`: a pass asks on
//! condition from it, and where it can't be opened, asks every read in full,
//! says so once, and passes all the same.

// Shared with `sync.rs`, which uses the rest of it.
#[allow(dead_code)]
#[path = "support/github.rs"]
mod hub;
use hub::{Pulls, cn, ledger};

/// Two passes of `o/r` with `--data` in `data`: each one's stderr, and how
/// many of GitHub's answers were asked for on condition.
fn two_passes(blocked: bool) -> (usize, Vec<String>) {
    let (url, state) = hub::github_with(&[("o/r", Pulls::Empty)]);
    let dir = ledger(&url);
    let files = tempfile::tempdir().unwrap();
    let data = files.path().join("data");
    std::fs::create_dir(&data).unwrap();
    if blocked {
        // Something else where the cache's directory would be.
        std::fs::write(data.join("cache"), "not a directory").unwrap();
    }
    let (config, policy) = (
        files.path().join("flow.json"),
        files.path().join("policy.json"),
    );
    std::fs::write(&config, "{}").unwrap();
    std::fs::write(&policy, "{}").unwrap();
    let mut said = Vec::new();
    for _ in 0..2 {
        let out = cn(
            dir.path(),
            &url,
            &[
                "flow",
                "pass",
                "o/r",
                "--data",
                data.to_str().unwrap(),
                "--config",
                config.to_str().unwrap(),
                "--policy",
                policy.to_str().unwrap(),
            ],
        );
        assert!(out.status.success(), "{out:?}");
        said.push(String::from_utf8(out.stderr).unwrap());
    }
    let conditional = state.lock().unwrap().conditional;
    (conditional, said)
}

#[test]
fn a_pass_runs_with_no_store_when_the_store_cant_be_kept() {
    let (kept, _) = two_passes(false);
    assert!(kept > 0, "a store kept nothing to ask on condition");
    let (plain, said) = two_passes(true);
    assert_eq!(plain, 0, "asked on condition with no store");
    for stderr in said {
        assert_eq!(
            stderr.matches("GitHub's answers aren't kept").count(),
            1,
            "{stderr}"
        );
    }
}
