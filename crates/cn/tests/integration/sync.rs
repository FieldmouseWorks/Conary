//! `cn sync` against a GitHub on localhost: its lines and exit statuses, as
//! burrow's `burrow-ledger-sync` reads them (0 synced, 75 booked for five
//! minutes on, anything else failed).

use serde_json::Value;

use crate::hub::{self, Pulls, cn, ledger};

/// `cn sync` of `repos`: its exit status, and each line's repo and outcome.
fn sync(github: &[(&str, Pulls)], repos: &[&str]) -> (Option<i32>, Vec<(String, String)>) {
    let url = hub::github(github);
    let dir = ledger(&url);
    let mut args = vec!["sync"];
    args.extend(repos);
    let out = cn(dir.path(), &url, &args);
    eprintln!("{}", String::from_utf8_lossy(&out.stderr));
    let lines = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            let stopped = if v["stopped"] == true { " stopped" } else { "" };
            (
                v["repo"].as_str().unwrap().into(),
                format!("{}{stopped}", v["outcome"].as_str().unwrap()),
            )
        })
        .collect();
    (out.status.code(), lines)
}

fn ended(each: &[(&str, &str)]) -> Vec<(String, String)> {
    each.iter()
        .map(|(r, o)| (r.to_string(), o.to_string()))
        .collect()
}

#[test]
fn one_repo_exits_0_when_synced_75_when_github_is_unavailable_and_1_when_it_failed() {
    let r = "FieldmouseWorks/remi";
    assert_eq!(
        sync(&[(r, Pulls::Empty)], &[r]),
        (Some(0), ended(&[(r, "done")]))
    );
    assert_eq!(
        sync(&[(r, Pulls::Unavailable)], &[r]),
        (Some(75), ended(&[(r, "unavailable")]))
    );
    assert_eq!(
        sync(&[(r, Pulls::Missing)], &[r]),
        (Some(1), ended(&[(r, "failed")]))
    );
    // Gathered, then GitHub down for the anchor: the sync stopped, and
    // asking again later is the fix.
    assert_eq!(
        sync(&[(r, Pulls::ThenDown)], &[r]),
        (Some(75), ended(&[(r, "unavailable stopped")]))
    );
}

#[test]
fn several_repos_each_get_a_line_and_the_exit_says_the_worst() {
    let [a, b, c] = ["o/a", "o/b", "o/c"];
    let all = [
        (a, Pulls::Unavailable),
        (b, Pulls::Missing),
        (c, Pulls::Empty),
    ];
    assert_eq!(
        sync(&all, &[a, b, c]),
        (
            Some(1),
            ended(&[(a, "unavailable"), (b, "failed"), (c, "done")])
        )
    );
    assert_eq!(
        sync(&all, &[a, c]),
        (Some(75), ended(&[(a, "unavailable"), (c, "done")]))
    );
    assert_eq!(
        sync(&all, &[c, c]),
        (Some(0), ended(&[(c, "done"), (c, "done")]))
    );
}

/// `cn sync` keeps GitHub's answers in the ledger's cache and asks on
/// condition after; where the cache can't be opened, it asks every read in
/// full, says so once, and syncs all the same.
#[test]
fn a_sync_runs_with_no_store_when_the_store_cant_be_kept() {
    let r = "o/r";
    let run = |blocked: bool| {
        let (url, state) = hub::github_with(&[(r, Pulls::Empty)]);
        let dir = ledger(&url);
        if blocked {
            // Something else where the cache's directory would be.
            let store = dir.path().join("cache");
            if store.is_dir() {
                std::fs::remove_dir_all(&store).unwrap();
            }
            std::fs::write(&store, "not a directory").unwrap();
        }
        let mut said = Vec::new();
        for _ in 0..2 {
            let out = cn(dir.path(), &url, &["sync", r]);
            assert!(out.status.success(), "{out:?}");
            said.push(String::from_utf8(out.stderr).unwrap());
        }
        let conditional = state.lock().unwrap().conditional;
        (conditional, said)
    };
    let (kept, _) = run(false);
    assert!(kept > 0, "a store kept nothing to ask on condition");
    let (plain, said) = run(true);
    assert_eq!(plain, 0, "asked on condition with no store");
    for stderr in said {
        assert_eq!(
            stderr.matches("GitHub's answers aren't kept").count(),
            1,
            "{stderr}"
        );
    }
}

#[test]
fn stewardless_env_syncs_and_invalid_steward_config_fails_fast() {
    use std::process::Command;

    let r = "o/r";
    let url = hub::github(&[(r, Pulls::Empty)]);
    let dir = ledger(&url);
    let run = |envs: &[(&str, &str)], args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cn"));
        cmd.args(args)
            .env_clear()
            .env("CONARY_LEDGER", dir.path())
            .env("GITHUB_API_URL", &url)
            .env("CONARY_ANCHOR_REPO", hub::ANCHOR)
            .env("GH_TOKEN", "a token");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    };

    // Unset reviewers/own-contexts and empty string values both sync cleanly.
    for envs in [
        &[][..],
        &[("CONARY_OWN_CONTEXTS", ""), ("CONARY_REVIEWERS", "")][..],
    ] {
        let out = run(envs, &["sync", r]);
        assert!(out.status.success(), "{envs:?}: {out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let line: Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(line["repo"], r);
        assert_eq!(line["outcome"], "done");
    }

    // Non-empty own-context without reviewers fails fast before emitting repo lines.
    for envs in [
        &[("CONARY_OWN_CONTEXTS", "review-settled")][..],
        &[
            ("CONARY_OWN_CONTEXTS", "review-settled"),
            ("CONARY_REVIEWERS", ""),
        ][..],
    ] {
        let out = run(envs, &["sync", r]);
        assert_eq!(out.status.code(), Some(1), "{envs:?}: {out:?}");
        assert!(
            out.stdout.is_empty(),
            "expected no stdout on config error: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // --reconcile-outside-since in steward-gated mode fails fast.
    let out = run(
        &[
            ("CONARY_OWN_CONTEXTS", "review-settled"),
            ("CONARY_REVIEWERS", "fieldmouse-steward:1"),
        ],
        &["sync", "--reconcile-outside-since", "1000", r],
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        out.stdout.is_empty(),
        "expected no stdout on config error: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn init_if_missing_initializes_fresh_ledger_and_ledger_access_normalizes_it() {
    let r = "o/r";
    let url = hub::github(&[(r, Pulls::Empty)]);
    let dir = tempfile::tempdir().unwrap();
    assert!(!dir.path().join("anchor").exists());

    let out = cn(dir.path(), &url, &["sync", "--init-if-missing", r]);
    assert!(
        out.status.success(),
        "sync --init-if-missing failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dir.path().join("anchor").exists());
    assert!(dir.path().join("key.pub").exists());

    // Running `cn ledger access` for our own user succeeds on the initialized ledger.
    let uid = std::fs::metadata(dir.path()).unwrap();
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap();
    let my_uid = std::os::unix::fs::MetadataExt::uid(&uid).to_string();
    if let Some(user) = passwd.lines().find_map(|l| {
        let mut f = l.split(':');
        let name = f.next()?;
        let _pw = f.next()?;
        (f.next()? == my_uid).then_some(name)
    }) {
        let out = cn(dir.path(), &url, &["ledger", "access", user]);
        assert!(
            out.status.success(),
            "cn ledger access failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
