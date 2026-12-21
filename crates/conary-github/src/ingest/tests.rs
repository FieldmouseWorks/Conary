use ed25519_dalek::SigningKey;
use serde_json::{Value, json};

use super::*;
use crate::sim::{Call, Hub};

const BASE: &str = "1111111111111111111111111111111111111111";
const FORK: &str = "2222222222222222222222222222222222222222";
const HEAD: &str = "3333333333333333333333333333333333333333";
const HEAD2: &str = "4444444444444444444444444444444444444444";
const MERGE: &str = "5555555555555555555555555555555555555555";
const REBASED: &str = "6666666666666666666666666666666666666666";
const DEV: &str = "7777777777777777777777777777777777777777";
const DEV_FORK: &str = "8888888888888888888888888888888888888888";
const STEWARD: &str = "fieldmouse-steward";
const CONNECTOR: &str = "chatgpt-codex-connector[bot]";

const REPO: &str = "FieldmouseWorks/burrow";

fn repo() -> Repo {
    REPO.parse().unwrap()
}

fn config() -> Config {
    Config {
        reviewers: [crate::sim::account(STEWARD)].into(),
        review_authors: [crate::sim::account(CONNECTOR)].into(),
        review_adapter: crate::reviews::ReviewAdapter::Codex,
        own_contexts: vec!["review-settled".into()],
        reconcile_outside_since: None,
        trust: None,
    }
}

fn pr(number: u64, head: &str, state: &str, merged: bool) -> Value {
    json!({
        "number": number,
        "state": state,
        "title": "autoland: merge only the head that was checked",
        "body": "Refs #61\n\nhttps://claude.ai/code/session_01Abc",
        "user": {"login": "TusanHomichi", "id": crate::sim::id("TusanHomichi"), "type": "User"},
        "updated_at": "2026-10-27T11:00:00Z",
        "merged_at": if merged { json!("2026-10-27T12:00:00Z") } else { Value::Null },
        "merge_commit_sha": if merged { json!(MERGE) } else { Value::Null },
        "base": {"sha": BASE, "ref": "main", "repo": {"default_branch": "main"}},
        "head": {"sha": head, "ref": "claude/x"},
    })
}

fn marker(reviewer: &str, head: &str, base: &str, findings: u64) -> String {
    format!(
        "**Codex review**: nothing found.\n\n<!-- {reviewer}-review:v1 &#123;\"commit_sha\": \"{head}\", \"base\": \"{base}\", \"findings\": {findings}&#125; -->"
    )
}

fn review(id: u64, login: &str, head: &str, body: String) -> Value {
    json!({
        "user": {"login": login, "id": crate::sim::id(login), "type": "User"},
        "body": body,
        "commit_id": head,
        "html_url": format!("https://github.com/x/y/pull/9#pullrequestreview-{id}"),
    })
}

/// GitHub as the tests find it: PR 9 open at HEAD, forked from trunk at
/// FORK, which 8 has moved on to BASE since, and dev forked from trunk
/// before that at DEV_FORK; HEAD2 another head forked at FORK; and 9
/// squashed onto trunk as MERGE, after 8, as if it had merged.
fn fake() -> Hub {
    let f = Hub::new(REPO, DEV_FORK);
    f.change(FORK, DEV_FORK, "fork");
    f.change(DEV, DEV_FORK, "dev");
    f.change(BASE, FORK, "8");
    f.set_branch(REPO, "main", BASE);
    f.set_branch(REPO, "dev", DEV);
    for head in [HEAD, HEAD2] {
        f.change(head, FORK, head);
    }
    f.put_commit(MERGE, &[BASE], false);
    f.link(REPO, MERGE, &[9]);
    f.link(REPO, BASE, &[8]);
    f.put_pulls(REPO, [pr(9, HEAD, "open", false)]);
    f.put_checks(HEAD,
        json!([
            {"id": 1, "name": "check / check", "status": "completed", "conclusion": "success",
             "html_url": "https://github.com/x/y/actions/runs/1/job/1"},
            {"id": 2, "name": "refused", "status": "completed", "conclusion": "skipped", "html_url": null},
            {"id": 3, "name": "slow", "status": "in_progress", "conclusion": null, "html_url": null},
        ]),
    );
    f.put_statuses(
        HEAD,
        json!([
            // The train's word that it's landing this head: not a check.
            {"context": "conary/train", "state": "success", "target_url": null,
             "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "User"}, "created_at": "2026-10-27T11:59:30Z"},
            {"context": "gate", "state": "success", "target_url": "https://remi/gate/2"},
            {"context": "review-settled", "state": "success", "target_url": null,
             "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "User"}, "created_at": "2026-10-27T11:59:00Z"},
            {"context": "gate", "state": "failure", "target_url": "https://remi/gate/1"},
            {"context": "gate", "state": "pending", "target_url": null},
        ]),
    );
    f.put_reviews(
        REPO,
        9,
        json!([
            review(1, STEWARD, HEAD, marker("codex", HEAD, "main", 2)),
            review(2, STEWARD, HEAD, marker("codex", HEAD, "main", 0)),
            // Not the steward: text in a comment, whatever it says.
            review(3, "someone", HEAD, marker("codex", HEAD, "main", 0)),
            // About the PR on its old base, before it was retargeted.
            review(4, STEWARD, HEAD, marker("codex", HEAD, "dev", 0)),
        ]),
    );
    f
}

fn open() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let lock = conary_core::log::Lock::take(dir.path()).unwrap();
    let store = Store::open(lock, SigningKey::from_bytes(&[5; 32]), None).unwrap();
    (dir, store)
}

/// A sync as `cn sync` runs one, gathered, then recorded, that refused
/// nothing: what it recorded.
fn synced(store: &mut Store, f: &Hub) -> Result<Vec<Ingested>, IngestError> {
    synced_with(store, f, f, &config())
}

fn synced_with(
    store: &mut Store,
    f: &dyn Source,
    forge: &dyn Verify,
    cfg: &Config,
) -> Result<Vec<Ingested>, IngestError> {
    let gathered = gather(
        f,
        forge,
        cfg,
        &repo(),
        Some(&crate::cache::Cache::beside(store.dir())),
        Some(store.ledger()),
    )?;
    let got = sync(store, f, forge, gathered)?;
    assert_eq!(got.refused, []);
    Ok(got.ingested)
}

fn sha(s: &str) -> CommitId {
    s.parse().unwrap()
}

#[test]
fn an_open_pr_is_recorded_with_its_intent_revision_and_evidence() {
    let (_dir, mut store) = open();
    let got = pull(&mut store, &fake(), &fake(), &config(), &repo(), 9).unwrap();
    let c = store.ledger().change(got.change).unwrap();

    assert_eq!(c.pr, 9);
    assert_eq!(c.author.kind, ActorKind::Agent);
    assert_eq!(c.author.login, "TusanHomichi");
    assert_eq!(
        c.author.session.as_deref(),
        Some("https://claude.ai/code/session_01Abc")
    );
    let intent = c.intent.as_ref().unwrap();
    assert_eq!(
        intent.summary,
        "autoland: merge only the head that was checked"
    );
    assert_eq!(intent.task.as_deref(), Some("fieldmouseworks/burrow#61"));

    assert_eq!(c.revisions.len(), 1);
    assert_eq!(
        (c.revisions[0].base.as_str(), c.revisions[0].head.as_str()),
        (FORK, HEAD)
    );
    let revision = RevisionId::new(&sha(FORK), &sha(HEAD));
    assert_eq!(c.revisions[0].id, revision);

    let seen: Vec<_> = c
        .evidence
        .iter()
        .map(|e| (e.kind, e.check.as_str(), e.result))
        .collect();
    assert_eq!(
        seen,
        [
            (CheckKind::Ci, "check / check", Outcome::Pass),
            (CheckKind::Ci, "gate", Outcome::Fail),
            (CheckKind::Ci, "gate", Outcome::Pass),
            (CheckKind::Review, "codex", Outcome::Fail),
            (CheckKind::Review, "codex", Outcome::Pass),
        ]
    );
    assert!(c.evidence.iter().all(|e| e.revision == revision));
    assert_eq!(c.status(), Status::Open);
    // Observe, intent, revision and five pieces of evidence.
    assert_eq!(got.recorded, 8);
}

#[test]
fn ingesting_again_records_nothing_new() {
    let (_dir, mut store) = open();
    let f = fake();
    let first = pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    let again = pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    assert_eq!(
        again,
        Ingested {
            recorded: 0,
            ..first
        }
    );
}

#[test]
fn a_new_head_is_a_new_revision_and_the_old_evidence_stays_on_the_old_one() {
    let (_dir, mut store) = open();
    let f = fake();
    let change = pull(&mut store, &f, &f, &config(), &repo(), 9)
        .unwrap()
        .change;
    f.put_pulls(REPO, [pr(9, HEAD2, "open", false)]);
    let got = pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    assert_eq!(got.change, change);
    // The new revision only: the old head's markers don't name this one.
    assert_eq!(got.recorded, 1);
    let c = store.ledger().change(change).unwrap();
    assert_eq!(c.revisions.len(), 2);
    let old = RevisionId::new(&sha(FORK), &sha(HEAD));
    assert!(c.evidence.iter().all(|e| e.revision == old));
}

#[test]
fn a_head_pushed_back_to_an_older_one_is_that_revision_again_and_current() {
    let (_dir, mut store) = open();
    let f = fake();
    let change = pull(&mut store, &f, &f, &config(), &repo(), 9)
        .unwrap()
        .change;
    let old = RevisionId::new(&sha(FORK), &sha(HEAD));
    f.put_pulls(REPO, [pr(9, HEAD2, "open", false)]);
    pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    f.put_pulls(REPO, [pr(9, HEAD, "open", false)]);
    assert_eq!(
        pull(&mut store, &f, &f, &config(), &repo(), 9)
            .unwrap()
            .recorded,
        1
    );
    let c = store.ledger().change(change).unwrap();
    assert_eq!(c.revisions.len(), 2);
    assert_eq!(c.current, Some(old));
    assert_eq!(
        pull(&mut store, &f, &f, &config(), &repo(), 9)
            .unwrap()
            .recorded,
        0
    );
}

#[test]
fn a_merged_pr_lands_on_the_commit_it_made() {
    let (_dir, mut store) = open();
    let f = fake();
    f.put_pulls(REPO, [pr(9, HEAD, "closed", true)]);
    let change = pull(&mut store, &f, &f, &config(), &repo(), 9)
        .unwrap()
        .change;
    let c = store.ledger().landed_as(&repo(), &sha(MERGE)).unwrap();
    assert_eq!(c.id, change);
    let landing = c.landing.as_ref().unwrap();
    assert_eq!(landing.before, sha(BASE));
    assert_eq!(landing.revision, RevisionId::new(&sha(FORK), &sha(HEAD)));
    // What it landed on, and no more: a status GitHub shows from that login.
    assert_eq!(
        landing.by,
        Authority::Status {
            login: STEWARD.into(),
            id: Some(crate::sim::id(STEWARD)),
        }
    );
    assert_eq!(
        pull(&mut store, &f, &f, &config(), &repo(), 9)
            .unwrap()
            .recorded,
        0
    );
}

#[test]
fn closing_and_reopening_are_recorded_and_a_reopened_pr_can_land() {
    let (_dir, mut store) = open();
    let f = fake();
    let change = pull(&mut store, &f, &f, &config(), &repo(), 9)
        .unwrap()
        .change;
    let status = |s: &Store| s.ledger().change(change).unwrap().status();

    f.put_pulls(REPO, [pr(9, HEAD, "closed", false)]);
    pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    assert_eq!(status(&store), Status::Closed);
    f.put_pulls(REPO, [pr(9, HEAD, "open", false)]);
    pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    assert_eq!(status(&store), Status::Open);

    // Closed, then reopened and merged between two looks: both are recorded.
    f.put_pulls(REPO, [pr(9, HEAD, "closed", false)]);
    pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    f.put_pulls(REPO, [pr(9, HEAD, "closed", true)]);
    assert_eq!(
        pull(&mut store, &f, &f, &config(), &repo(), 9)
            .unwrap()
            .recorded,
        2
    );
    assert_eq!(status(&store), Status::Landed);
}

#[test]
fn backfill_takes_every_pr_and_who_made_it() {
    let (_dir, mut store) = open();
    let f = fake();
    let mut bot = pr(10, HEAD2, "open", false);
    bot["user"] =
        json!({"login": "renovate[bot]", "id": crate::sim::id("renovate[bot]"), "type": "Bot"});
    let mut person = pr(11, HEAD2, "open", false);
    person["body"] = Value::Null;
    f.put_pull(REPO, bot);
    f.put_pull(REPO, person);

    let got = backfill(&mut store, &f, &f, &config(), &repo()).unwrap();
    assert_eq!(got.ingested.len(), 3);
    let kind = |n| store.ledger().by_pr(&repo(), n).unwrap().author.kind;
    assert_eq!(
        (kind(9), kind(10), kind(11)),
        (ActorKind::Agent, ActorKind::Bot, ActorKind::Person)
    );
    let person = store.ledger().by_pr(&repo(), 11).unwrap();
    assert_eq!(person.intent.as_ref().unwrap().task, None);
}

#[test]
fn tasks_are_read_from_the_body() {
    let r = repo();
    assert_eq!(
        task(&r, "Closes #7").as_deref(),
        Some("fieldmouseworks/burrow#7")
    );
    assert_eq!(
        task(&r, "fixes FieldmouseWorks/remi#37 and refs #2").as_deref(),
        Some("FieldmouseWorks/remi#37")
    );
    let thread = "https://claude.ai/code/project/chan_01Ad?thread=cmsg_01Ad";
    let body = format!("_Requested by **Peter** · [project thread]({thread})_\n\nRefs #3");
    assert_eq!(task(&r, &body).as_deref(), Some("fieldmouseworks/burrow#3"));
    let body = format!("_Requested by **Peter** · [project thread]({thread})_");
    assert_eq!(task(&r, &body).as_deref(), Some(thread));
    let t3 = "t3-thread://v2/env-00000000/thread-11111111";
    assert_eq!(
        task(&r, &format!("See [thread]({t3}).")).as_deref(),
        Some(t3)
    );
    assert_eq!(
        task(&r, &format!("Refs #9\n\n[thread]({t3})")).as_deref(),
        Some("fieldmouseworks/burrow#9")
    );
    assert_eq!(task(&r, &format!("```text\n{t3}\n```")), None);
    assert_eq!(task(&r, "issue #7, see #8"), None);
}

#[test]
fn actors_read_neutral_markers_and_t3_thread_links() {
    let base_pr: PullRequest = serde_json::from_value(pr(12, HEAD, "open", false)).unwrap();

    // Neutral marker sets Agent + session and wins over URLs elsewhere in the body.
    let body = "Summary\n\n<!-- conary-session: t3:00000000-0000-0000-0000-000000000001 -->\n";
    let got = actor(&base_pr, body);
    assert_eq!(got.kind, ActorKind::Agent);
    assert_eq!(
        got.session.as_deref(),
        Some("t3:00000000-0000-0000-0000-000000000001")
    );

    let t3 = "t3-thread://v2/env-00000000/thread-11111111";
    let with_marker_and_urls = format!(
        "Quotes https://claude.ai/code/session_old and {t3}\n\n<!-- conary-session: t3:chosen -->"
    );
    assert_eq!(
        actor(&base_pr, &with_marker_and_urls).session.as_deref(),
        Some("t3:chosen")
    );

    // A bare or markdown-linked t3-thread:// URI sets Agent + session without a marker.
    let got = actor(&base_pr, &format!("Opened from [Seamless T3]({t3})."));
    assert_eq!(got.kind, ActorKind::Agent);
    assert_eq!(got.session.as_deref(), Some(t3));

    // Markers and t3-thread URIs inside fenced code blocks are ignored, as are
    // malformed markers (blank, whitespace inside token, oversized, or unclosed).
    let fenced = format!(
        "```html\n<!-- conary-session: t3:example -->\n{t3}\n```\n\
         <!-- conary-session:   -->\n\
         <!-- conary-session: has spaces -->\n\
         <!-- conary-session: {} -->\n\
         <!-- conary-session: unclosed",
        "x".repeat(MAX_SESSION_LEN + 1)
    );
    let got = actor(&base_pr, &fenced);
    assert_eq!(got.kind, ActorKind::Person);
    assert_eq!(got.session, None);

    // An undo PR mentioning a t3 session in its reason/marker is not attributed to it.
    let undo_body = format!(
        "Revert {t3}\n\n<!-- conary-undo: {{\"reverts\":[],\"asked\":{{\"actor\":{{\"session\":\"{t3}\"}}}},\"reason\":\"Revert {t3}\"}} -->"
    );
    let said = Undo::without(&undo_body, &[&format!("Revert {t3}")]);
    let got = actor(&base_pr, &said);
    assert_eq!(got.kind, ActorKind::Person);
    assert_eq!(got.session, None);
    assert_eq!(task(&repo(), &said), None);
}

#[test]
fn sync_takes_open_prs_and_closed_ones_it_hasnt_finished() {
    let (_dir, mut store) = open();
    let f = fake();
    f.put_pulls(
        REPO,
        [pr(9, HEAD, "open", false), pr(10, HEAD2, "open", false)],
    );
    assert_eq!(synced(&mut store, &f).unwrap().len(), 2);

    // 9 merged and 11 opened and closed between two syncs; 10 is still open.
    f.put_pulls(
        REPO,
        [
            pr(9, HEAD, "closed", true),
            pr(10, HEAD2, "open", false),
            pr(11, HEAD2, "closed", false),
        ],
    );
    let got = synced(&mut store, &f).unwrap();
    let prs: Vec<u64> = got
        .iter()
        .map(|g| store.ledger().change(g.change).unwrap().pr)
        .collect();
    assert_eq!(prs, [10, 9, 11]);
    let status = |n| store.ledger().by_pr(&repo(), n).unwrap().status();
    assert_eq!(
        (status(9), status(10), status(11)),
        (Status::Landed, Status::Open, Status::Closed)
    );

    // Finished PRs aren't read again.
    let got = synced(&mut store, &f).unwrap();
    assert_eq!(got.len(), 1);
}

#[test]
fn sync_asks_an_open_pr_s_merge_base_once_until_it_moves() {
    let (_dir, mut store) = open();
    let f = fake();
    f.put_pulls(REPO, [pr(9, HEAD, "open", false)]);
    synced(&mut store, &f).unwrap();
    let asked = f.count(Call::MergeBase);
    assert_eq!(asked, 1);
    // Every event on the repo syncs it again; its base and head haven't moved.
    synced(&mut store, &f).unwrap();
    synced(&mut store, &f).unwrap();
    assert_eq!(f.count(Call::MergeBase), asked);
    // A push is a new pair.
    f.put_pulls(REPO, [pr(9, HEAD2, "open", false)]);
    synced(&mut store, &f).unwrap();
    assert_eq!(f.count(Call::MergeBase), asked + 1);
}

#[test]
fn a_squash_github_hasnt_linked_to_its_pr_yet_is_recorded_once_it_has() {
    // GitHub shows the PR merged a moment before it links its squash to
    // the PR: nothing is said of the merge until then, and then it lands.
    let (_dir, mut store) = open();
    let f = fake();
    f.put_pulls(REPO, [pr(9, HEAD, "closed", true)]);
    f.link(REPO, MERGE, &[]);
    let change = pull(&mut store, &f, &f, &config(), &repo(), 9)
        .unwrap()
        .change;
    let ledger = store.ledger();
    assert_eq!(ledger.change(change).unwrap().status(), Status::Open);
    assert!(ledger.outside().is_empty());
    assert!(ledger.landed_as(&repo(), &sha(MERGE)).is_none());
    f.link(REPO, MERGE, &[9]);
    let synced = synced(&mut store, &f).unwrap();
    assert_eq!(synced.len(), 1);
    let ledger = store.ledger();
    assert_eq!(ledger.landed_as(&repo(), &sha(MERGE)).unwrap().id, change);
    assert!(ledger.outside().is_empty());
}

#[test]
fn a_rebase_lands_from_trunk_before_its_first_commit() {
    let (_dir, mut store) = open();
    let f = fake();
    f.put_pulls(REPO, [pr(9, HEAD, "closed", true)]);
    // 9's two commits rebased onto 8: REBASED, then MERGE on top of it.
    f.put_commit(MERGE, &[REBASED], false);
    f.put_commit(REBASED, &[BASE], false);
    f.link(REPO, REBASED, &[9]);
    pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    let landing = store.ledger().by_pr(&repo(), 9).unwrap().landing.clone();
    assert_eq!(landing.unwrap().before, sha(BASE));
}

#[test]
fn a_merge_commit_lands_from_its_first_parent() {
    let (_dir, mut store) = open();
    let f = fake();
    f.put_pulls(REPO, [pr(9, HEAD, "closed", true)]);
    // Linked to 9 or not, a merge's first parent is trunk before it.
    f.put_commit(MERGE, &[BASE, HEAD], true);
    f.link(REPO, BASE, &[9]);
    pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    let landing = store.ledger().by_pr(&repo(), 9).unwrap().landing.clone();
    assert_eq!(landing.unwrap().before, sha(BASE));
}

#[test]
fn a_merge_the_steward_didnt_settle_is_outside_not_a_landing() {
    // An admin's bypass: GitHub merged a head the steward never settled.
    // A push straight to trunk: the merge commit is the PR's own head.
    let bypass = |f: &Hub| {
        f.put_statuses(HEAD, json!([]));
    };
    let pushed = |f: &Hub| {
        f.edit_pull(REPO, 9, |p| p["merge_commit_sha"] = json!(HEAD));
        f.put_commit(HEAD, &[BASE], false);
        f.link(REPO, HEAD, &[9]);
    };
    // A push is no merge GitHub has yet to link: its head isn't linked.
    let pushed_unlinked = |f: &Hub| {
        pushed(f);
        f.link(REPO, HEAD, &[]);
    };
    // Its status posted by someone other than the steward, or only before
    // the PR was retargeted onto trunk.
    let forged = |f: &Hub| {
        f.put_statuses(
            HEAD,
            json!([{"context": "review-settled", "state": "success", "target_url": null,
                 "creator": {"login": "TusanHomichi", "id": crate::sim::id("TusanHomichi"), "type": "User"}}]),
        );
    };
    let stale = |f: &Hub| {
        f.put_statuses(
            HEAD,
            json!([{"context": "review-settled", "state": "success", "target_url": null,
                 "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "User"},
                 "created_at": "2026-10-27T11:00:00Z"}]),
        );
        f.put_event(REPO, 9, "base_ref_changed", "2026-10-27T11:30:00Z");
    };
    // Merged while the steward was still reviewing, and settled after: it
    // wasn't the steward's merge, and an undated word can't be placed.
    let late = |f: &Hub| {
        f.put_statuses(
            HEAD,
            json!([{"context": "review-settled", "state": "success", "target_url": null,
                 "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "User"},
                 "created_at": "2026-10-27T12:05:00Z"},
                {"context": "review-settled", "state": "pending", "target_url": null,
                 "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "User"},
                 "created_at": "2026-10-27T11:50:00Z"}]),
        );
    };
    let undated = |f: &Hub| {
        f.put_statuses(
            HEAD,
            json!([{"context": "review-settled", "state": "success", "target_url": null,
                 "creator": {"login": STEWARD, "id": crate::sim::id(STEWARD), "type": "User"}}]),
        );
    };
    // Merged locally and pushed: a merge commit of another head, or of this
    // one that GitHub didn't make, though the steward settled the head.
    let local = |f: &Hub| {
        f.put_commit(MERGE, &[BASE, HEAD2], true);
        f.link(REPO, MERGE, &[]);
    };
    let local_same_head = |f: &Hub| {
        f.put_commit(MERGE, &[BASE, HEAD], false);
        f.link(REPO, MERGE, &[]);
    };
    for (how, change_it) in [
        ("bypass", &bypass as &dyn Fn(&Hub)),
        ("pushed", &pushed),
        ("pushed, unlinked", &pushed_unlinked),
        ("forged", &forged),
        ("stale", &stale),
        ("late", &late),
        ("undated", &undated),
        ("local", &local),
        ("local same head", &local_same_head),
    ] {
        let (_dir, mut store) = open();
        let f = fake();
        f.put_pulls(REPO, [pr(9, HEAD, "closed", true)]);
        change_it(&f);
        let after = f.pull_json(REPO, 9)["merge_commit_sha"]
            .as_str()
            .unwrap()
            .to_owned();
        let change = pull(&mut store, &f, &f, &config(), &repo(), 9)
            .unwrap()
            .change;
        let ledger = store.ledger();
        assert_eq!(
            ledger.change(change).unwrap().status(),
            Status::Closed,
            "{how}"
        );
        assert!(ledger.landed_as(&repo(), &sha(&after)).is_none());
        let outside = ledger.outside();
        assert_eq!(outside.len(), 1);
        // GitHub doesn't say where trunk was before, so it isn't guessed.
        assert_eq!(
            (outside[0].before.as_ref(), &outside[0].after),
            (None, &sha(&after))
        );
        assert_eq!(
            pull(&mut store, &f, &f, &config(), &repo(), 9)
                .unwrap()
                .recorded,
            0
        );
        // And sync leaves it be.
        assert!(synced(&mut store, &f).unwrap().is_empty());
    }
}

#[test]
fn a_pr_merged_in_another_prs_landing_closes_without_a_second_one() {
    // 10's head came onto trunk in 9's landing, which GitHub links to 9.
    // Either read first, 9 lands and 10 closes.
    for order in [[9, 10], [10, 9]] {
        let (_dir, mut store) = open();
        let f = fake();
        f.put_pulls(
            REPO,
            [pr(9, HEAD, "closed", true), pr(10, HEAD, "closed", true)],
        );
        for n in order {
            pull(&mut store, &f, &f, &config(), &repo(), n).unwrap();
        }
        let ledger = store.ledger();
        assert_eq!(ledger.landed_as(&repo(), &sha(MERGE)).unwrap().pr, 9);
        let ten = ledger.by_pr(&repo(), 10).unwrap();
        assert_eq!(ten.status(), Status::Closed, "{order:?}");
        assert!(ledger.outside().is_empty());
    }
}

#[test]
fn ingest_validates_steward_gated_and_stewardless_configs() {
    let (_dir, mut store) = open();
    let f = fake();
    for valid in [
        Config::default(),
        Config {
            own_contexts: vec![crate::ingest::TRAIN_CONTEXT.into()],
            ..Config::default()
        },
        Config {
            reconcile_outside_since: Some(1_000),
            ..Config::default()
        },
    ] {
        assert!(valid.check().is_ok(), "{valid:?}");
    }
    for invalid in [
        // Steward-gated requires reviewers.
        Config {
            reviewers: Default::default(),
            ..config()
        },
        // Blank contexts are rejected.
        Config {
            own_contexts: vec!["".into()],
            ..Config::default()
        },
        Config {
            own_contexts: vec!["   ".into()],
            ..Config::default()
        },
        // Reconciling outside merges is only allowed in stewardless mode.
        Config {
            reconcile_outside_since: Some(1_000),
            ..config()
        },
    ] {
        assert!(matches!(
            pull(&mut store, &f, &f, &invalid, &repo(), 9),
            Err(IngestError::Config(_))
        ));
        assert!(matches!(
            gather(
                &f,
                &f,
                &invalid,
                &repo(),
                Some(&crate::cache::Cache::beside(store.dir())),
                None,
            ),
            Err(IngestError::Config(_))
        ));
        assert!(matches!(
            backfill(&mut store, &f, &f, &invalid, &repo()),
            Err(IngestError::Config(_))
        ));
    }
    assert!(store.head().is_none());
}

#[test]
fn a_pr_merged_into_another_branch_closes_without_landing() {
    let (_dir, mut store) = open();
    let f = fake();
    let mut into_dev = pr(9, HEAD, "closed", true);
    into_dev["base"] = json!({"sha": DEV, "ref": "dev", "repo": {"default_branch": "main"}});
    f.put_pulls(REPO, [into_dev]);
    let change = pull(&mut store, &f, &f, &config(), &repo(), 9)
        .unwrap()
        .change;
    let ledger = store.ledger();
    assert_eq!(ledger.change(change).unwrap().status(), Status::Closed);
    assert!(ledger.landed_as(&repo(), &sha(MERGE)).is_none() && ledger.outside().is_empty());
    assert!(synced(&mut store, &f).unwrap().is_empty());
}

/// 9 retargeted from main to dev with its head unchanged: a new revision.
fn retarget(f: &Hub) {
    let mut on_dev = pr(9, HEAD, "open", false);
    on_dev["base"] = json!({"sha": DEV, "ref": "dev", "repo": {"default_branch": "dev"}});
    f.put_pulls(REPO, [on_dev]);
}

#[test]
fn results_from_before_a_retarget_stay_on_the_old_revision() {
    let (_dir, mut store) = open();
    let f = fake();
    let change = pull(&mut store, &f, &f, &config(), &repo(), 9)
        .unwrap()
        .change;
    let old = RevisionId::new(&sha(FORK), &sha(HEAD));
    let new = RevisionId::new(&sha(DEV_FORK), &sha(HEAD));

    // Seen on the old revision already: not bound to the new one, though
    // nothing says when they came. The marker about 9 on dev is the new
    // revision's own.
    retarget(&f);
    assert_eq!(
        pull(&mut store, &f, &f, &config(), &repo(), 9)
            .unwrap()
            .recorded,
        2
    );
    let c = store.ledger().change(change).unwrap();
    assert!(c.revision(new).is_some());
    let on = |c: &conary_core::ledger::Change, r| -> Vec<String> {
        c.evidence
            .iter()
            .filter(|e| e.revision == r)
            .map(|e| e.check.clone())
            .collect()
    };
    assert_eq!(on(c, new), ["codex"]);
    assert_eq!(on(c, old).len(), 5);

    // Never seen, from before the retarget: left out. After it: bound.
    f.put_event(REPO, 9, "base_ref_changed", "2026-10-27T13:00:00Z");
    f.put_checks(
        HEAD,
        json!([
            {"id": 4, "name": "before", "status": "completed", "conclusion": "success",
             "html_url": "https://github.com/x/y/actions/runs/2/job/2",
             "started_at": "2026-10-27T12:59:59Z"},
            {"id": 5, "name": "unknown", "status": "completed", "conclusion": "success",
             "html_url": "https://github.com/x/y/actions/runs/3/job/3"},
            {"id": 6, "name": "after", "status": "completed", "conclusion": "success",
             "html_url": "https://github.com/x/y/actions/runs/4/job/4",
             "started_at": "2026-10-27T13:00:01Z"},
        ]),
    );
    pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    let c = store.ledger().change(change).unwrap();
    assert_eq!(on(c, new), ["codex", "after"]);
}

mod attest;
mod pass;
mod reread;
mod spelling;
mod stewardless;
mod sync;
mod undo;

/// The connector's summary comment `id`, by `login`, as it keeps it for a
/// review of `of` that's `status`, last updated `at`.
fn summary(
    id: u64,
    login: &str,
    of: &str,
    status: &str,
    findings: Option<bool>,
    at: &str,
) -> Value {
    let state = json!({
        "code_review": {"commit_sha": of, "has_any_findings": findings, "status": status},
        "security_review": {"commit_sha": null, "has_any_findings": null, "status": null},
    });
    json!({
        "user": {"login": login, "id": crate::sim::id(login), "type": "Bot"},
        "body": format!("<!-- codex-pull-request-review-summary -->\n<!-- codex-review-state:v1 {state} -->\n\n## Codex Review Summary"),
        "created_at": at,
        "updated_at": at,
        "html_url": format!("https://github.com/x/y/pull/9#issuecomment-{id}"),
    })
}

/// The connector's review `id` with findings, on `on`, at `at`.
fn findings(id: u64, on: &str, at: &str) -> Value {
    let mut r = review(
        id,
        CONNECTOR,
        on,
        format!("### Codex Review\n\n**Reviewed commit:** `{}`\n", &on[..10]),
    );
    r["submitted_at"] = json!(at);
    r
}

#[test]
fn the_reviewers_word_on_the_head_is_recorded_as_a_review_never_attested() {
    let (_dir, mut store) = open();
    let f = fake();
    f.put_reviews(
        REPO,
        9,
        json!([
            findings(11, HEAD, "2026-10-27T11:10:00Z"),
            // On another head: about that one, not this.
            findings(12, HEAD2, "2026-10-27T11:11:00Z"),
            // Not the connector: text in a review, whatever it says.
            review(
                13,
                "someone",
                HEAD,
                "**Reviewed commit:** `3333333333`".into()
            ),
        ]),
    );
    f.put_comments(
        REPO,
        9,
        json!([
            summary(
                1,
                CONNECTOR,
                HEAD,
                "completed",
                Some(false),
                "2026-10-27T11:20:00Z"
            ),
            summary(
                2,
                "someone",
                HEAD,
                "completed",
                Some(false),
                "2026-10-27T11:21:00Z"
            ),
            summary(
                3,
                CONNECTOR,
                HEAD2,
                "completed",
                Some(false),
                "2026-10-27T11:22:00Z"
            ),
            // Begun, not finished: no verdict yet.
            summary(4, CONNECTOR, HEAD, "running", None, "2026-10-27T11:23:00Z"),
        ]),
    );
    let got = pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    let c = store.ledger().change(got.change).unwrap();
    let reviews: Vec<_> = c
        .evidence
        .iter()
        .filter(|e| e.kind == CheckKind::Review)
        .map(|e| {
            (
                e.check.as_str(),
                e.result,
                e.source.as_str(),
                e.attest.is_some(),
            )
        })
        .collect();
    assert_eq!(
        reviews,
        // Oldest first: its findings at 11:10, then its clean word at 11:20.
        [
            (
                "codex",
                Outcome::Fail,
                "https://github.com/x/y/pull/9#pullrequestreview-11 at 2026-10-27T11:10:00Z",
                false
            ),
            (
                "codex",
                Outcome::Pass,
                "https://github.com/x/y/pull/9#issuecomment-1 at 2026-10-27T11:20:00Z",
                false
            ),
        ]
    );
    let revision = RevisionId::new(&sha(FORK), &sha(HEAD));
    assert!(c.evidence.iter().all(|e| e.revision == revision));

    // With no reviewer configured, nothing it says is recorded.
    let (_dir, mut store) = open();
    let none = Config {
        review_authors: Default::default(),
        ..config()
    };
    let got = pull(&mut store, &f, &f, &none, &repo(), 9).unwrap();
    let c = store.ledger().change(got.change).unwrap();
    assert!(!c.evidence.iter().any(|e| e.kind == CheckKind::Review));
}

#[test]
fn the_reviewers_word_from_before_a_retarget_is_not_the_new_revisions() {
    let (_dir, mut store) = open();
    let f = fake();
    f.put_reviews(REPO, 9, json!([]));
    retarget(&f);
    f.put_event(REPO, 9, "base_ref_changed", "2026-10-27T13:00:00Z");
    // Its posts name the commit, not the base: one dated before the
    // retarget may be about the old base.
    f.put_comments(
        REPO,
        9,
        json!([
            summary(
                1,
                CONNECTOR,
                HEAD,
                "completed",
                Some(true),
                "2026-10-27T12:59:59Z"
            ),
            summary(
                2,
                CONNECTOR,
                HEAD,
                "completed",
                Some(false),
                "2026-10-27T13:00:01Z"
            ),
        ]),
    );
    let got = pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    let c = store.ledger().change(got.change).unwrap();
    let reviews: Vec<_> = c
        .evidence
        .iter()
        .filter(|e| e.kind == CheckKind::Review)
        .map(|e| (e.result, e.source.as_str()))
        .collect();
    assert_eq!(
        reviews,
        [(
            Outcome::Pass,
            "https://github.com/x/y/pull/9#issuecomment-2 at 2026-10-27T13:00:01Z"
        )]
    );
}

#[test]
fn each_rewrite_of_the_reviewers_summary_is_a_word_of_its_own() {
    let (_dir, mut store) = open();
    let f = fake();
    let words = |store: &Store, change| -> Vec<Outcome> {
        store
            .ledger()
            .change(change)
            .unwrap()
            .evidence
            .iter()
            .filter(|e| e.kind == CheckKind::Review)
            .map(|e| e.result)
            .collect()
    };
    f.put_reviews(REPO, 9, json!([]));
    // Clean, then findings on another look at the same head, then clean
    // again: the connector rewrites the one summary each time.
    let clean = |at| json!([summary(1, CONNECTOR, HEAD, "completed", Some(false), at)]);
    f.put_comments(REPO, 9, clean("2026-10-27T11:20:00Z"));
    let change = pull(&mut store, &f, &f, &config(), &repo(), 9)
        .unwrap()
        .change;
    f.put_comments(
        REPO,
        9,
        json!([summary(
            1,
            CONNECTOR,
            HEAD,
            "completed",
            Some(true),
            "2026-10-27T11:30:00Z"
        )]),
    );
    pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    f.put_comments(REPO, 9, clean("2026-10-27T11:40:00Z"));
    pull(&mut store, &f, &f, &config(), &repo(), 9).unwrap();
    // The ledger's last word is the reviewer's last word.
    assert_eq!(
        words(&store, change),
        [Outcome::Pass, Outcome::Fail, Outcome::Pass]
    );
    // Read again unchanged, it's the same word, recorded once.
    assert_eq!(
        pull(&mut store, &f, &f, &config(), &repo(), 9)
            .unwrap()
            .recorded,
        0
    );
    assert_eq!(words(&store, change).len(), 3);
}
