//! The machine's own accounts are matched by their ids, never by their
//! logins (Conary#656). Its App renamed is still itself, on what it posted
//! before the rename as on what it posts after, and an account that took
//! its old login is a stranger. The configuration names each account by
//! the login it had: renaming an App is a display change.
use super::flow_pass_case::{Case, REPO};
use super::flow_pass_lock::moves;
use super::head;
use crate::anchor;
use crate::api::Source;
use crate::flow::*;
use crate::sim::{Call, Hub, REMI, STEWARD};
use conary_core::log;
use serde_json::json;

/// The steward's App's bot after its App is renamed.
const RENAMED: &str = "renamed-steward[bot]";
/// Another App, which takes the steward's login once the rename frees it.
const SQUATTER: &str = "squatter[bot]";

/// Renames the steward's App, and has another App take its old login.
fn squat(hub: &Hub) {
    hub.rename(STEWARD, RENAMED);
    hub.rename(SQUATTER, STEWARD);
}

/// Whether a sealed judgment `by` posts on PR 3 is read as its verdict, with
/// the steward's account the one whose verdicts are read.
fn judged(h: &Hub, by: &str) -> bool {
    let s = Settings {
        judge_key: Some(SealKey::from_hex(&"a".repeat(64)).unwrap()),
        verdict_authors: [crate::sim::account(STEWARD)].into(),
        ..crate::sim::settings()
    };
    let revision = Revision::from(&h.pull(REMI, 3).unwrap());
    let generation = h.comments(REMI, 3).unwrap().len() as u64 + 1;
    let body = (s.judge_key.as_ref().unwrap())
        .judgment_by(
            REMI,
            3,
            Judgment::Pass,
            &revision,
            generation,
            super::judge_provenance(),
            super::judged_for_everything(h, REMI),
        )
        .unwrap();
    h.flow_comment(REMI, 3, by, &body);
    let f = read(
        h,
        &REMI.parse().unwrap(),
        3,
        &conary_core::Policy::parse(br#"{"r2":["^secrets/"]}"#).unwrap(),
        s,
        &[crate::sim::account("owner")].into(),
    )
    .unwrap();
    f.judgment.is_some()
}

/// The login GitHub shows on PR 3's newest comment.
fn shown(h: &Hub) -> String {
    let comments = h.comments(REMI, 3).unwrap();
    comments
        .last()
        .unwrap()
        .user
        .as_ref()
        .unwrap()
        .login
        .clone()
}

#[test]
fn a_renamed_apps_verdict_is_still_its_own() {
    let (h, _, _) = super::flow::setup();
    h.rename(STEWARD, RENAMED);
    assert!(judged(&h, STEWARD));
    assert_eq!(shown(&h), RENAMED);
}

#[test]
fn an_account_with_a_verdict_authors_old_login_and_another_id_is_a_stranger() {
    let (h, _, _) = super::flow::setup();
    squat(&h);
    assert!(!judged(&h, SQUATTER));
    // GitHub shows it under the login the configuration names.
    assert_eq!(shown(&h), STEWARD);
    // The steward's own, under its new login, still counts.
    assert!(judged(&h, STEWARD));
}

/// Between the App's rename and the deploy that names its new login, the
/// flow writes `review-settled`, reads it back under the new login, and
/// lands on it.
#[test]
fn a_renamed_app_reads_its_own_review_settled_and_lands() {
    let c = Case::new();
    c.clean_review();
    c.hub.rename(STEWARD, RENAMED);
    let report = c.pass(jobs::now(), false).remove(0);
    assert_eq!(report.error, None);
    assert_eq!(c.hub.count(Call::Land), 1);
    let settled = (c.hub.statuses(REPO, &head(3)).unwrap().into_iter())
        .find(|s| s.context == SETTLED && s.state == "success")
        .unwrap();
    assert_eq!(settled.creator.unwrap().login, RENAMED);
    let store = c.store.borrow();
    let change = store.ledger().by_pr(&REPO.parse().unwrap(), 3).unwrap();
    assert!(change.landing.is_some());
}

/// PR 3, merged by hand with `by`'s settled success its head's one status,
/// as a sync ingests it into a ledger of its own: the moves it records of
/// that merge.
fn ingested(c: &Case, by: &str, rename: impl Fn(&Hub)) -> Vec<&'static str> {
    let head = head(3);
    c.hub.put_statuses(
        &head,
        json!([{"context": SETTLED, "state": "success", "description": "settled",
               "created_at": c.hub.now(),
               "creator": {"login": by, "id": crate::sim::id(by), "type": "Bot"}}]),
    );
    let message = crate::train::Message::new("by hand", 3, []);
    let after = c.hub.squash(REPO, 3, &head, &message).unwrap();
    rename(&c.hub);
    let dir = tempfile::tempdir().unwrap();
    let key = log::key_path(dir.path());
    anchor::init(dir.path(), &key, &c.hub, "conary-test/sync").unwrap();
    let signing = log::load_signing_key(&key).unwrap();
    let mut sync = anchor::open(dir.path(), signing, &c.hub, "conary-test/sync").unwrap();
    let config = crate::flow::ledger::config(&c.config.settings);
    crate::ingest::pull(&mut sync.store, &c.hub, &config, &REPO.parse().unwrap(), 3).unwrap();
    drop(sync);
    moves(dir.path(), &after)
}

/// A merge the steward settled before its App was renamed, ingested again
/// after: still a landing, on its settled status, which GitHub now shows
/// under the new login.
#[test]
fn a_merge_settled_before_a_rename_is_still_a_landing_after_it() {
    let c = Case::new();
    assert_eq!(
        ingested(&c, STEWARD, |h| h.rename(STEWARD, RENAMED)),
        ["land"]
    );
}

/// A merge settled by an account that took the steward's old login is no
/// landing: trunk moved outside one.
#[test]
fn a_merge_settled_by_an_account_with_the_stewards_old_login_is_outside() {
    let c = Case::new();
    assert_eq!(ingested(&c, SQUATTER, squat), ["outside"]);
}

/// The flow's receipt for a merge it asked for names the account whose
/// settled status it saw by id. Its merge's answer lost, and the merge at
/// the second of a newer status, the receipt is what says the merge was on
/// the settled head: after the App's rename it still does. A receipt saved
/// before receipts held ids names its account by login, and still does
/// without a rename.
#[test]
fn a_permission_receipt_finds_its_status_across_a_rename() {
    for (legacy, renamed) in [(false, true), (true, false), (false, false)] {
        let c = Case::new();
        c.clean_review();
        c.hub.lose(Call::Land);
        assert!(c.pass(jobs::now(), false).remove(0).error.is_some());
        let data = Data::open(c.dir.path(), &REPO.parse().unwrap()).unwrap();
        let mut record = data.load(3).unwrap();
        let permission = (record.landing.as_mut().unwrap().permission.as_mut()).unwrap();
        assert_eq!(permission.id, Some(crate::sim::id(STEWARD)));
        let at = permission.at.clone();
        if legacy {
            permission.id = None;
        }
        data.save(3, &record).unwrap();
        drop(data);
        let mut statuses = c.hub.statuses_json(&head(3));
        statuses[0]["created_at"] = json!(at);
        c.hub.put_statuses(&head(3), statuses);
        c.hub.edit_pull(REPO, 3, |p| p["merged_at"] = json!(at));
        if renamed {
            c.hub.rename(STEWARD, RENAMED);
        }
        c.hub.heal(Call::Land);
        c.pass(jobs::now() + 1, false);
        let store = c.store.borrow();
        let change = store.ledger().by_pr(&REPO.parse().unwrap(), 3).unwrap();
        let case = format!("legacy {legacy}, renamed {renamed}");
        assert!(change.landing.is_some(), "{case}");
        assert!(store.ledger().outside().is_empty(), "{case}");
        assert_eq!(c.hub.count(Call::Land), 1, "{case}");
    }
}
