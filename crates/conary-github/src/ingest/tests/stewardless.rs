//! Stewardless direct GitHub PR merges (`Authority::Merge`) and append-only
//! reconciliation of post-steward `Outside` + `Closed` PRs.

use conary_core::policy::Paths;

use super::*;
use crate::api::{Comment, Commit, History};

fn stewardless() -> Config {
    Config::default()
}

fn actor_json(login: &str) -> Value {
    json!({
        "login": login,
        "id": crate::sim::id(login),
        "type": "User",
    })
}

#[test]
fn stewardless_squash_rebase_and_merge_commit_land_with_merge_authority() {
    // 1. Squash merge with `pr.merged_by` populated (single-PR read).
    let (_dir, mut store) = open();
    let f = fake();
    f.put_statuses(HEAD, json!([]));
    let mut p = pr(9, HEAD, "closed", true);
    p["merged_by"] = actor_json("TusanHomichi");
    f.put_pulls(REPO, [p]);
    let got = pull(&mut store, &f, &f, &stewardless(), &repo(), 9).unwrap();
    assert!(!got.settled);
    let c = store.ledger().change(got.change).unwrap();
    assert_eq!(c.status(), Status::Landed);
    let landing = c.landing.as_ref().unwrap();
    assert_eq!(landing.before, sha(BASE));
    assert_eq!(landing.after, sha(MERGE));
    assert_eq!(
        landing.by,
        Authority::Merge {
            login: Some("TusanHomichi".into()),
            id: Some(crate::sim::id("TusanHomichi")),
        }
    );
    assert!(store.ledger().outside().is_empty());

    // 2. Rebase merge (2 commits on top of BASE, linked to PR 9) via sync:
    // list endpoint omits `merged_by`, timeline `merged` event provides actor.
    let (_dir, mut store) = open();
    let f = fake();
    f.put_statuses(HEAD, json!([]));
    f.put_pulls(REPO, [pr(9, HEAD, "closed", true)]);
    f.put_commit(MERGE, &[REBASED], false);
    f.put_commit(REBASED, &[BASE], false);
    f.link(REPO, REBASED, &[9]);
    f.put_timeline_events(
        REPO,
        9,
        json!([{
            "event": "merged",
            "commit_id": MERGE,
            "created_at": "2026-10-27T12:00:00Z",
            "actor": actor_json("alice"),
        }]),
    );
    synced_with(&mut store, &f, &f, &stewardless()).unwrap();
    let c = store.ledger().by_pr(&repo(), 9).unwrap();
    assert_eq!(c.status(), Status::Landed);
    let landing = c.landing.as_ref().unwrap();
    assert_eq!(landing.before, sha(BASE));
    assert_eq!(
        landing.by,
        Authority::Merge {
            login: Some("alice".into()),
            id: Some(crate::sim::id("alice")),
        }
    );

    // 3. GitHub-signed 2-parent merge commit with absent merger (`None`).
    let (_dir, mut store) = open();
    let f = fake();
    f.put_statuses(HEAD, json!([]));
    f.put_pulls(REPO, [pr(9, HEAD, "closed", true)]);
    f.put_commit(MERGE, &[BASE, HEAD], true);
    pull(&mut store, &f, &f, &stewardless(), &repo(), 9).unwrap();
    let c = store.ledger().by_pr(&repo(), 9).unwrap();
    assert_eq!(c.status(), Status::Landed);
    let landing = c.landing.as_ref().unwrap();
    assert_eq!(landing.before, sha(BASE));
    assert_eq!(
        landing.by,
        Authority::Merge {
            login: None,
            id: None,
        }
    );
}

#[test]
fn stewardless_timeline_matches_merged_event_by_commit_id() {
    let (_dir, mut store) = open();
    let f = fake();
    f.put_statuses(HEAD, json!([]));
    f.put_pulls(REPO, [pr(9, HEAD, "closed", true)]);
    f.put_timeline_events(
        REPO,
        9,
        json!([
            {
                "event": "merged",
                "commit_id": HEAD2,
                "created_at": "2026-10-27T11:00:00Z",
                "actor": actor_json("wrong"),
            },
            {
                "event": "merged",
                "commit_id": MERGE,
                "created_at": "2026-10-27T12:00:00Z",
                "actor": actor_json("merger"),
            },
        ]),
    );
    pull(&mut store, &f, &f, &stewardless(), &repo(), 9).unwrap();
    let landing = store
        .ledger()
        .by_pr(&repo(), 9)
        .unwrap()
        .landing
        .clone()
        .unwrap();
    assert_eq!(
        landing.by,
        Authority::Merge {
            login: Some("merger".into()),
            id: Some(crate::sim::id("merger")),
        }
    );
}

#[test]
fn stewardless_direct_pushes_and_local_merges_stay_outside() {
    let pushed = |f: &Hub| {
        f.edit_pull(REPO, 9, |p| p["merge_commit_sha"] = json!(HEAD));
        f.put_commit(HEAD, &[BASE], false);
        f.link(REPO, HEAD, &[9]);
    };
    let pushed_unlinked = |f: &Hub| {
        pushed(f);
        f.link(REPO, HEAD, &[]);
    };
    let local = |f: &Hub| {
        f.put_commit(MERGE, &[BASE, HEAD2], true);
        f.link(REPO, MERGE, &[]);
    };
    let local_same_head = |f: &Hub| {
        f.put_commit(MERGE, &[BASE, HEAD], false);
        f.link(REPO, MERGE, &[]);
    };
    for (how, change_it) in [
        ("pushed", &pushed as &dyn Fn(&Hub)),
        ("pushed_unlinked", &pushed_unlinked),
        ("local", &local),
        ("local_same_head", &local_same_head),
    ] {
        let (_dir, mut store) = open();
        let f = fake();
        f.put_statuses(HEAD, json!([]));
        f.put_pulls(REPO, [pr(9, HEAD, "closed", true)]);
        change_it(&f);
        let after = f.pull_json(REPO, 9)["merge_commit_sha"]
            .as_str()
            .unwrap()
            .to_owned();
        let change = pull(&mut store, &f, &f, &stewardless(), &repo(), 9)
            .unwrap()
            .change;
        let ledger = store.ledger();
        assert_eq!(
            ledger.change(change).unwrap().status(),
            Status::Closed,
            "{how}"
        );
        assert!(ledger.landed_as(&repo(), &sha(&after)).is_none(), "{how}");
        assert_eq!(ledger.outside().len(), 1, "{how}");
        assert_eq!(ledger.outside()[0].after, sha(&after), "{how}");
    }
}

#[test]
fn stewardless_non_trunk_and_piggybacked_merges_close_without_landing_or_outside() {
    let (_dir, mut store) = open();
    let f = fake();
    let mut non_trunk = pr(9, HEAD, "closed", true);
    non_trunk["base"] = json!({"sha": DEV, "ref": "dev", "repo": {"default_branch": "main"}});
    f.put_pulls(REPO, [non_trunk]);
    pull(&mut store, &f, &f, &stewardless(), &repo(), 9).unwrap();
    let ledger = store.ledger();
    assert_eq!(ledger.by_pr(&repo(), 9).unwrap().status(), Status::Closed);
    assert!(ledger.outside().is_empty());

    // Piggybacked: 10's head came onto trunk in 9's landing.
    let (_dir, mut store) = open();
    let f = fake();
    f.put_statuses(HEAD, json!([]));
    f.put_pulls(
        REPO,
        [pr(9, HEAD, "closed", true), pr(10, HEAD, "closed", true)],
    );
    pull(&mut store, &f, &f, &stewardless(), &repo(), 10).unwrap();
    pull(&mut store, &f, &f, &stewardless(), &repo(), 9).unwrap();
    let ledger = store.ledger();
    assert_eq!(ledger.landed_as(&repo(), &sha(MERGE)).unwrap().pr, 9);
    assert_eq!(ledger.by_pr(&repo(), 10).unwrap().status(), Status::Closed);
    assert!(ledger.outside().is_empty());
}

#[test]
fn reconciling_outside_merges_reopens_and_lands_only_since_cutoff() {
    const OLD_MERGE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const PUSH_HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let (_dir, mut store) = open();
    let f = fake();
    f.change(PUSH_HEAD, FORK, "direct push");
    f.put_commit(OLD_MERGE, &[DEV_FORK], false);
    f.link(REPO, OLD_MERGE, &[8]);
    f.put_statuses(HEAD, json!([]));
    f.put_statuses(HEAD2, json!([]));
    f.put_statuses(PUSH_HEAD, json!([]));

    let mut pr8 = pr(8, HEAD2, "closed", true);
    pr8["merge_commit_sha"] = json!(OLD_MERGE);
    let mut pr9 = pr(9, HEAD, "closed", true);
    pr9["merged_by"] = actor_json("TusanHomichi");
    let mut pr10 = pr(10, PUSH_HEAD, "closed", true);
    pr10["merge_commit_sha"] = json!(PUSH_HEAD);
    f.link(REPO, PUSH_HEAD, &[10]);
    f.put_pulls(REPO, [pr8, pr9, pr10]);

    // Step 1: Under old steward-gated config, pr8 is recorded as Outside at t=1000 (< cutoff=2000).
    pull(&mut store, &f, &f, &config(), &repo(), 8).unwrap();
    // Simulate pr9 and pr10 recorded as Outside at t=2500 (>= cutoff=2000).
    // (Use a store wrapper or record_at? `pull` uses now(), so seed via `synced_with` or direct record_at;
    // since `pull` uses wall clock, set cutoff between t_old and t_new!)
    let t_after_pr8 = conary_core::store::now() + 10;
    std::thread::sleep(std::time::Duration::from_millis(20));

    pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    pull(&mut store, &f, &f, &config(), &repo(), 10).unwrap();

    for n in [8, 9, 10] {
        assert_eq!(
            store.ledger().by_pr(&repo(), n).unwrap().status(),
            Status::Closed
        );
    }
    assert_eq!(store.ledger().outside().len(), 3);

    // Step 2: Routine stewardless sync (reconcile_outside_since = None) leaves all 3 Closed.
    assert!(
        synced_with(&mut store, &f, &f, &stewardless())
            .unwrap()
            .is_empty()
    );
    for n in [8, 9, 10] {
        assert_eq!(
            store.ledger().by_pr(&repo(), n).unwrap().status(),
            Status::Closed
        );
    }

    // Step 3: Reconciliation since `t_after_pr8`:
    // - pr8 (Outside before cutoff) stays Closed.
    // - pr9 (GitHub squash merge after cutoff) appends Reopen + Land(Authority::Merge).
    // - pr10 (direct push after cutoff) stays Closed with NO duplicate Outside op.
    let reconcile = Config {
        reconcile_outside_since: Some(t_after_pr8),
        ..stewardless()
    };
    let got = synced_with(&mut store, &f, &f, &reconcile).unwrap();
    assert!(got.iter().any(|g| g.pr == 9 && g.recorded > 0), "{got:?}");

    let ledger = store.ledger();
    assert_eq!(ledger.by_pr(&repo(), 8).unwrap().status(), Status::Closed);
    let c9 = ledger.by_pr(&repo(), 9).unwrap();
    assert_eq!(c9.status(), Status::Landed);
    assert_eq!(
        c9.landing.as_ref().unwrap().by,
        Authority::Merge {
            login: Some("TusanHomichi".into()),
            id: Some(crate::sim::id("TusanHomichi")),
        }
    );
    assert_eq!(ledger.by_pr(&repo(), 10).unwrap().status(), Status::Closed);
    // Still exactly 3 Outside ops (no duplicate Outside for pr10).
    assert_eq!(ledger.outside().len(), 3);

    // Step 4: Running reconciliation again records 0 new ops.
    let again = synced_with(&mut store, &f, &f, &reconcile).unwrap();
    assert!(
        again.iter().all(|g| g.recorded == 0),
        "expected no new ops on second reconcile: {again:?}"
    );
}

#[test]
fn stewardless_competing_undo_stays_outside_and_is_not_reconciled() {
    let (_dir, mut store) = open();
    let f = fake();
    f.put_statuses(HEAD, json!([]));
    f.put_statuses(HEAD2, json!([]));
    f.put_statuses(DEV, json!([]));

    // PR 9 lands cleanly in stewardless mode.
    f.put_pulls(REPO, [pr(9, HEAD, "closed", true)]);
    let x = pull(&mut store, &f, &f, &stewardless(), &repo(), 9)
        .unwrap()
        .change;

    // Open undo PR 10 for x.
    f.put_pull(REPO, pr(10, HEAD2, "open", false));
    let u10 = pull(&mut store, &f, &f, &stewardless(), &repo(), 10)
        .unwrap()
        .change;
    store
        .record(Body::Undo {
            change: u10,
            reverts: vec![x],
            asked: conary_core::op::Asked::Change,
            reason: Some("The landed change broke the health check".into()),
        })
        .unwrap();

    // Competing undo PR 11 on an own undo branch merges while PR 10 is still open.
    let marker = crate::undo::Marker {
        reverts: vec![x],
        asked: conary_core::op::Asked::Change,
        reason: "The landed change broke the health check".into(),
    };
    let mut pr11 = pr(11, DEV, "closed", true);
    pr11["merge_commit_sha"] = json!(REBASED);
    pr11["head"]["ref"] = json!(crate::undo::undo_branch(x, 2));
    pr11["head"]["repo"] = json!({"full_name": REPO, "default_branch": "main"});
    pr11["body"] = json!(format!("Undoes #9.\n\n{}", marker.line()));
    pr11["merged_by"] = actor_json("TusanHomichi");
    f.put_pull(REPO, pr11);
    f.put_commit(REBASED, &[MERGE], false);
    f.link(REPO, REBASED, &[11]);

    // Stewardless ingest sees PR 10 is in the way -> Outside + Closed.
    let u11 = pull(&mut store, &f, &f, &stewardless(), &repo(), 11)
        .unwrap()
        .change;
    assert_eq!(store.ledger().change(u11).unwrap().status(), Status::Closed);
    assert_eq!(store.ledger().change(x).unwrap().status(), Status::Landed);
    assert_eq!(store.ledger().outside().len(), 1);

    // Reconciliation must not turn PR 11 into a landing nor emit a duplicate Outside.
    let reconcile = Config {
        reconcile_outside_since: Some(0),
        ..stewardless()
    };
    let got = synced_with(&mut store, &f, &f, &reconcile).unwrap();
    assert!(got.iter().all(|g| g.recorded == 0), "{got:?}");
    assert_eq!(store.ledger().change(u11).unwrap().status(), Status::Closed);
    assert_eq!(store.ledger().change(x).unwrap().status(), Status::Landed);
    assert_eq!(store.ledger().outside().len(), 1);
}

#[test]
fn reconciling_sync_also_recovers_outside_prs_missing_from_recently_closed() {
    struct OmitRecentlyClosed<'a> {
        hub: &'a Hub,
        omit: u64,
    }

    impl Source for OmitRecentlyClosed<'_> {
        fn diff(&self, repo: &str, base: &str, head: &str) -> Result<String, ApiError> {
            self.hub.diff(repo, base, head)
        }
        fn comments(&self, repo: &str, pr: u64) -> Result<Vec<Comment>, ApiError> {
            self.hub.comments(repo, pr)
        }
        fn compare_commits(&self, repo: &str, base: &str, head: &str) -> Result<History, ApiError> {
            self.hub.compare_commits(repo, base, head)
        }
        fn pull(&self, repo: &str, number: u64) -> Result<PullRequest, ApiError> {
            self.hub.pull(repo, number)
        }
        fn pulls(&self, repo: &str, which: Pulls) -> Result<Vec<PullRequest>, ApiError> {
            let mut prs = self.hub.pulls(repo, which)?;
            if matches!(which, Pulls::RecentlyClosed) {
                prs.retain(|p| p.number != self.omit);
            }
            Ok(prs)
        }
        fn check_runs(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>, ApiError> {
            self.hub.check_runs(repo, sha)
        }
        fn annotations(
            &self,
            repo: &str,
            run: u64,
        ) -> Result<Vec<crate::api::Annotation>, ApiError> {
            Source::annotations(self.hub, repo, run)
        }
        fn statuses(&self, repo: &str, sha: &str) -> Result<Vec<CommitStatus>, ApiError> {
            self.hub.statuses(repo, sha)
        }
        fn reviews(&self, repo: &str, number: u64) -> Result<Vec<Review>, ApiError> {
            self.hub.reviews(repo, number)
        }
        fn commit(&self, repo: &str, sha: &str) -> Result<Commit, ApiError> {
            self.hub.commit(repo, sha)
        }
        fn commit_pulls(&self, repo: &str, sha: &str) -> Result<Vec<u64>, ApiError> {
            self.hub.commit_pulls(repo, sha)
        }
        fn timeline(&self, repo: &str, number: u64) -> Result<Vec<Event>, ApiError> {
            self.hub.timeline(repo, number)
        }
        fn merge_base(&self, repo: &str, a: &str, b: &str) -> Result<String, ApiError> {
            self.hub.merge_base(repo, a, b)
        }
        fn files(&self, repo: &str, base: &str, head: &str) -> Result<Paths, ApiError> {
            self.hub.files(repo, base, head)
        }
    }

    let (_dir, mut store) = open();
    let f = fake();
    f.put_statuses(HEAD, json!([]));
    let mut p9 = pr(9, HEAD, "closed", true);
    p9["merged_by"] = actor_json("TusanHomichi");
    let p10 = pr(10, HEAD, "closed", true);
    f.put_pulls(REPO, [p9, p10]);

    // Both recorded as Closed before stewardless fix (piggybacked PR #10 and
    // owning PR #9 sharing merge_commit_sha = MERGE).
    pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    pull(&mut store, &f, &f, &config(), &repo(), 10).unwrap();
    assert_eq!(
        store.ledger().by_pr(&repo(), 9).unwrap().status(),
        Status::Closed
    );
    assert_eq!(
        store.ledger().by_pr(&repo(), 10).unwrap().status(),
        Status::Closed
    );

    // Even when PR #9 has fallen off Pulls::RecentlyClosed while piggybacked
    // PR #10 (sharing MERGE) remains in RecentlyClosed, sync with
    // reconcile_outside_since discovers PR #9 via `commit_pulls` + `pull`.
    let masked = OmitRecentlyClosed { hub: &f, omit: 9 };
    let reconcile = Config {
        reconcile_outside_since: Some(0),
        ..stewardless()
    };
    let got = synced_with(&mut store, &masked, &f, &reconcile).unwrap();
    assert!(got.iter().any(|g| g.pr == 9 && g.recorded > 0), "{got:?}");
    let c9 = store.ledger().by_pr(&repo(), 9).unwrap();
    assert_eq!(c9.status(), Status::Landed);
    assert_eq!(
        c9.landing.as_ref().unwrap().by,
        Authority::Merge {
            login: Some("TusanHomichi".into()),
            id: Some(crate::sim::id("TusanHomichi")),
        }
    );
    assert_eq!(
        store.ledger().by_pr(&repo(), 10).unwrap().status(),
        Status::Closed
    );
}
