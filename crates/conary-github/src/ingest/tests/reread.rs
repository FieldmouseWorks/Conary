//! A closed PR a sync has finished is read again when it changed since:
//! reopened and closed between two syncs, pushed back to a revision it had,
//! or its base moved, asking GitHub once.

use super::*;

#[test]
fn sync_reads_a_closed_pr_again_when_it_changed_since() {
    let (_dir, mut store) = open();
    let f = fake();
    f.put_pulls(REPO, [pr(9, HEAD, "closed", false)]);
    synced(&mut store, &f).unwrap();
    let status = |s: &Store| s.ledger().by_pr(&repo(), 9).unwrap().status();
    assert_eq!(status(&store), Status::Closed);
    assert!(synced(&mut store, &f).unwrap().is_empty());

    // Reopened, pushed to and closed again between two syncs.
    f.put_pulls(REPO, [pr(9, HEAD2, "closed", false)]);
    assert_eq!(synced(&mut store, &f).unwrap().len(), 1);
    let c = store.ledger().by_pr(&repo(), 9).unwrap();
    assert_eq!(c.revisions.len(), 2);

    // Reopened, settled and merged between two syncs.
    f.put_statuses(
        HEAD2,
        json!([{"context": "review-settled", "state": "success", "target_url": null,
             "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "User"}, "created_at": "2026-10-27T11:59:00Z"}]),
    );
    f.put_pulls(REPO, [pr(9, HEAD2, "closed", true)]);
    assert_eq!(synced(&mut store, &f).unwrap().len(), 1);
    assert_eq!(status(&store), Status::Landed);
    assert!(synced(&mut store, &f).unwrap().is_empty());
}

#[test]
fn sync_reads_a_closed_pr_again_when_it_went_back_to_a_revision_it_had() {
    let (_dir, mut store) = open();
    let f = fake();
    let current = |s: &Store| s.ledger().by_pr(&repo(), 9).unwrap().current;
    let first = RevisionId::new(&sha(FORK), &sha(HEAD));
    f.put_pulls(REPO, [pr(9, HEAD, "closed", false)]);
    synced(&mut store, &f).unwrap();
    f.put_pulls(REPO, [pr(9, HEAD2, "closed", false)]);
    synced(&mut store, &f).unwrap();

    // Reopened, pushed back to its first head and closed again between two
    // syncs: that revision is current again, and nothing new is added.
    f.put_pulls(REPO, [pr(9, HEAD, "closed", false)]);
    assert_eq!(synced(&mut store, &f).unwrap().len(), 1);
    assert_eq!(current(&store), Some(first));
    assert_eq!(store.ledger().by_pr(&repo(), 9).unwrap().revisions.len(), 2);
    assert!(synced(&mut store, &f).unwrap().is_empty());

    // Retargeted, then back onto main, the same way.
    let mut on_dev = pr(9, HEAD, "closed", false);
    on_dev["base"] = json!({"sha": DEV, "ref": "dev", "repo": {"default_branch": "main"}});
    f.put_pulls(REPO, [on_dev]);
    synced(&mut store, &f).unwrap();
    f.put_pulls(REPO, [pr(9, HEAD, "closed", false)]);
    assert_eq!(synced(&mut store, &f).unwrap().len(), 1);
    assert_eq!(current(&store), Some(first));
    assert!(synced(&mut store, &f).unwrap().is_empty());
}

#[test]
fn sync_reads_a_closed_pr_again_when_its_base_changed_and_asks_github_once() {
    let (_dir, mut store) = open();
    let f = fake();
    f.put_pulls(REPO, [pr(9, HEAD, "closed", false)]);
    synced(&mut store, &f).unwrap();
    // Each closed PR's merge base is asked for once, then kept.
    let asked = f.count(Call::MergeBase);
    assert!(synced(&mut store, &f).unwrap().is_empty());
    assert_eq!(f.count(Call::MergeBase), asked);

    // Reopened, retargeted and closed again, its head and intent the same.
    let mut on_dev = pr(9, HEAD, "closed", false);
    on_dev["base"] = json!({"sha": DEV, "ref": "dev", "repo": {"default_branch": "main"}});
    f.put_pulls(REPO, [on_dev]);
    assert_eq!(synced(&mut store, &f).unwrap().len(), 1);
    let c = store.ledger().by_pr(&repo(), 9).unwrap();
    assert!(
        c.revision(RevisionId::new(&sha(DEV_FORK), &sha(HEAD)))
            .is_some()
    );
    assert!(synced(&mut store, &f).unwrap().is_empty());
}
