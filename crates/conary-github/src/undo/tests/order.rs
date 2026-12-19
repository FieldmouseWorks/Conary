//! Net-effect undo chains, real merge-time cutoffs, and trunk commit ordering.

use serde_json::json;

use super::*;

const REASON: &str = "Recent landings broke the health check";
const SESSION: &str = "https://claude.ai/code/session_01Order";

fn ts_ms(s: &str) -> i64 {
    s.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

/// Opens PR `number` in `remi` with its own patch `#<number>` on trunk,
/// optionally by `session`, settles and lands it, and stamps `merged_at`.
/// Returns the landed trunk commit sha.
fn merge_pr(hub: &Hub, number: u64, session: Option<&str>, merged_at: &str) -> String {
    let tip = hub.branch_at(REMI, "main").unwrap();
    let head = hub.add(&tip, &format!("#{number}"));
    hub.pr(REMI, number, &head);
    hub.edit_pull(REMI, number, |p| {
        p["title"] = json!(format!("tools: change {number}"));
        if let Some(session) = session {
            p["body"] = json!(format!("Session: {session}"));
        }
    });
    let sha = hub.steward_lands(REMI, number);
    hub.edit_pull(REMI, number, |p| {
        p["merged_at"] = json!(merged_at);
    });
    sha
}

/// Lands an already-opened PR on `hub` with `merged_at`.
fn land_pr_at(hub: &Hub, number: u64, merged_at: &str) -> String {
    let sha = hub.steward_lands(REMI, number);
    hub.edit_pull(REMI, number, |p| {
        p["merged_at"] = json!(merged_at);
    });
    sha
}

/// Records an already-recorded legacy `Body::Land` op (with no `landed_at`
/// field, stamped with ingestion time `ingest_at`) for a PR already merged on
/// `hub`.
fn record_legacy_landing(
    store: &mut Store,
    pr: u64,
    session: Option<&str>,
    before: &str,
    after: &str,
    ingest_at: i64,
) -> ChangeId {
    let change = ChangeId::new().unwrap();
    let head = format!("{pr:040x}");
    let rev = conary_core::RevisionId::new(&before.parse().unwrap(), &head.parse().unwrap());
    store
        .record_at(
            Body::Observe {
                change,
                repo: repo(),
                pr,
                author: Actor {
                    kind: ActorKind::Agent,
                    login: "TusanHomichi".into(),
                    id: None,
                    session: session.map(String::from),
                },
            },
            ingest_at,
        )
        .unwrap();
    store
        .record_at(
            Body::Intent {
                change,
                summary: format!("tools: change {pr}"),
                body: String::new(),
                task: None,
            },
            ingest_at,
        )
        .unwrap();
    store
        .record_at(
            Body::Revision {
                change,
                base: before.parse().unwrap(),
                head: head.parse().unwrap(),
            },
            ingest_at,
        )
        .unwrap();
    let land: Body = serde_json::from_value(json!({
        "op": "land",
        "change": change,
        "revision": rev,
        "before": before,
        "after": after,
        "by": {"kind": "status", "login": STEWARD},
    }))
    .unwrap();
    store.record_at(land, ingest_at).unwrap();
    change
}

fn since(store: &mut Store, hub: &Hub, cutoff: i64) -> Result<Undid, Stopped> {
    undo_since(store, hub, hub, &config(), &repo(), cutoff, REASON)
}

fn actor(store: &mut Store, hub: &Hub, session: &str) -> Result<Undid, Stopped> {
    undo_actor(store, hub, hub, &config(), session, REASON)
}

#[test]
fn repeating_since_after_rollback_lands_opens_nothing() {
    for ingest_rollback_first in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github();
        let t0 = "2026-10-29T12:00:00Z";
        let cutoff = ts_ms(t0);

        merge_pr(&hub, 10, None, "2026-10-29T12:00:10Z");
        merge_pr(&hub, 11, None, "2026-10-29T12:00:20Z");
        let a = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), 10)
            .unwrap()
            .change;
        let b = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), 11)
            .unwrap()
            .change;

        let first = since(&mut store, &hub, cutoff).unwrap();
        assert_eq!(first.undos.len(), 1);
        assert_eq!(first.undos[0].reverts, [b, a]);

        // The rollback PR lands after the cutoff.
        land_pr_at(&hub, first.undos[0].pr, "2026-10-29T12:00:30Z");
        if ingest_rollback_first {
            ingest::pull(
                &mut store,
                &hub,
                &hub,
                &config(),
                &repo(),
                first.undos[0].pr,
            )
            .unwrap();
        }
        let prs_before = hub.pull_numbers(REMI).len();

        // Repeating `undo --since T` must NOT revert the rollback PR.
        let err = since(&mut store, &hub, cutoff).unwrap_err();
        assert!(
            matches!(*err.error, UndoError::NoneLanded(Asked::Since { since }) if since == cutoff),
            "ingest_first={ingest_rollback_first}: {err}"
        );
        assert_eq!(hub.pull_numbers(REMI).len(), prs_before);
        assert_eq!(store.ledger().change(a).unwrap().status(), Kept::Reverted);
        assert_eq!(store.ledger().change(b).unwrap().status(), Kept::Reverted);

        // A new change landing after the rollback IS reverted, without touching the rollback.
        merge_pr(&hub, 12, None, "2026-10-29T12:00:40Z");
        let c = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), 12)
            .unwrap()
            .change;
        let second = since(&mut store, &hub, cutoff).unwrap();
        assert_eq!(second.undos.len(), 1);
        assert_eq!(second.undos[0].reverts, [c]);
        land_pr_at(&hub, second.undos[0].pr, "2026-10-29T12:00:50Z");
        ingest::pull(
            &mut store,
            &hub,
            &hub,
            &config(),
            &repo(),
            second.undos[0].pr,
        )
        .unwrap();
        let err = since(&mut store, &hub, cutoff).unwrap_err();
        assert!(
            matches!(*err.error, UndoError::NoneLanded(Asked::Since { since }) if since == cutoff),
            "{err}"
        );
    }
}

#[test]
fn since_handles_undo_chains_and_post_cutoff_undo_of_pre_cutoff_change() {
    // Case A: P landed before T; U reverts P and lands after T ->
    // `undo --since T` must revert U (restoring P), and repeating after W lands opens nothing.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github();
        let cutoff = ts_ms("2026-10-29T12:00:15Z");

        merge_pr(&hub, 10, None, "2026-10-29T12:00:10Z");
        let p = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), 10)
            .unwrap()
            .change;
        let u = undo(&mut store, &hub, &hub, &config(), p, REASON).unwrap();
        land_pr_at(&hub, u.pr, "2026-10-29T12:00:20Z");
        ingest::pull(&mut store, &hub, &hub, &config(), &repo(), u.pr).unwrap();
        assert_eq!(store.ledger().change(p).unwrap().status(), Kept::Reverted);

        let w = since(&mut store, &hub, cutoff).unwrap();
        assert_eq!(w.undos.len(), 1);
        assert_eq!(w.undos[0].reverts, [u.change]);

        land_pr_at(&hub, w.undos[0].pr, "2026-10-29T12:00:30Z");
        ingest::pull(&mut store, &hub, &hub, &config(), &repo(), w.undos[0].pr).unwrap();
        assert_eq!(store.ledger().change(p).unwrap().status(), Kept::Landed);

        let prs_before = hub.pull_numbers(REMI).len();
        let err = since(&mut store, &hub, cutoff).unwrap_err();
        assert!(matches!(*err.error, UndoError::NoneLanded(_)), "{err}");
        assert_eq!(hub.pull_numbers(REMI).len(), prs_before);
    }

    // Case B: A > T, U > T reverts A, W > T reverts U (restoring A) ->
    // even when W landed unread on GitHub, `undo --since T` must revert W,
    // and once X reverts W and lands, repeating opens nothing.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github();
        let cutoff = ts_ms("2026-10-29T12:00:05Z");

        merge_pr(&hub, 10, None, "2026-10-29T12:00:10Z");
        let a = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), 10)
            .unwrap()
            .change;
        let u = since(&mut store, &hub, cutoff).unwrap().undos.remove(0);
        land_pr_at(&hub, u.pr, "2026-10-29T12:00:20Z");
        ingest::pull(&mut store, &hub, &hub, &config(), &repo(), u.pr).unwrap();

        let w = undo(&mut store, &hub, &hub, &config(), u.change, REASON).unwrap();
        // Land W on GitHub without ingesting it first: `undo_since` must refresh U's undo tree.
        land_pr_at(&hub, w.pr, "2026-10-29T12:00:30Z");

        let x = since(&mut store, &hub, cutoff).unwrap();
        assert_eq!(x.undos.len(), 1);
        assert_eq!(x.undos[0].reverts, [w.change]);
        land_pr_at(&hub, x.undos[0].pr, "2026-10-29T12:00:40Z");
        ingest::pull(&mut store, &hub, &hub, &config(), &repo(), x.undos[0].pr).unwrap();
        assert_eq!(store.ledger().change(a).unwrap().status(), Kept::Reverted);

        let prs_before = hub.pull_numbers(REMI).len();
        let err = since(&mut store, &hub, cutoff).unwrap_err();
        assert!(matches!(*err.error, UndoError::NoneLanded(_)), "{err}");
        assert_eq!(hub.pull_numbers(REMI).len(), prs_before);
    }

    // Case C: P <= T, U <= T reverts P (so P was absent at T), W > T reverts U (restoring P) ->
    // `undo --since T` must revert W, and once X reverts W and lands, repeating opens nothing.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github();
        let cutoff = ts_ms("2026-10-29T12:00:25Z");

        merge_pr(&hub, 10, None, "2026-10-29T12:00:10Z");
        let p = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), 10)
            .unwrap()
            .change;
        let u = undo(&mut store, &hub, &hub, &config(), p, REASON).unwrap();
        land_pr_at(&hub, u.pr, "2026-10-29T12:00:20Z");
        ingest::pull(&mut store, &hub, &hub, &config(), &repo(), u.pr).unwrap();

        let w = undo(&mut store, &hub, &hub, &config(), u.change, REASON).unwrap();
        // Land W after T without ingesting it first.
        land_pr_at(&hub, w.pr, "2026-10-29T12:00:30Z");

        let x = since(&mut store, &hub, cutoff).unwrap();
        assert_eq!(x.undos.len(), 1);
        assert_eq!(x.undos[0].reverts, [w.change]);
        land_pr_at(&hub, x.undos[0].pr, "2026-10-29T12:00:40Z");
        ingest::pull(&mut store, &hub, &hub, &config(), &repo(), x.undos[0].pr).unwrap();
        assert_eq!(store.ledger().change(p).unwrap().status(), Kept::Reverted);

        let err = since(&mut store, &hub, cutoff).unwrap_err();
        assert!(matches!(*err.error, UndoError::NoneLanded(_)), "{err}");
    }
}

#[test]
fn actor_selection_works_out_net_effect_of_self_and_external_undo_chains() {
    // Case A: session S lands A, then session S itself lands U reverting A ->
    // `undo --actor S` must NOT revert U and bring A back.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github();
        merge_pr(&hub, 10, Some(SESSION), "2026-10-29T12:00:10Z");
        let a = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), 10)
            .unwrap()
            .change;
        let revert = hub
            .make_commit(
                REMI,
                &hub.tree_at(TRUNK),
                &hub.branch_at(REMI, "main").unwrap(),
                "revert",
            )
            .unwrap();
        let branch = undo_branch(a, 1);
        hub.create_branch(REMI, &branch, &revert).unwrap();
        let marker = Marker {
            reverts: vec![a],
            asked: Asked::Change,
            reason: REASON.into(),
        };
        let body = format!("{REASON}\n\nSession: {SESSION}\n\n{}", marker.line());
        let u_pr = hub
            .open_pull(REMI, &branch, "main", "undo: #10", &body)
            .unwrap();
        land_pr_at(&hub, u_pr, "2026-10-29T12:00:20Z");
        let u = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), u_pr)
            .unwrap()
            .change;
        assert_eq!(
            store.ledger().change(u).unwrap().author.session.as_deref(),
            Some(SESSION)
        );
        assert_eq!(store.ledger().change(a).unwrap().status(), Kept::Reverted);

        let prs_before = hub.pull_numbers(REMI).len();
        let err = actor(&mut store, &hub, SESSION).unwrap_err();
        assert!(
            matches!(*err.error, UndoError::NoneLanded(Asked::Actor { .. })),
            "{err}"
        );
        assert_eq!(hub.pull_numbers(REMI).len(), prs_before);
    }

    // Case B: another session lands B, then session S lands U reverting B ->
    // `undo --actor S` MUST revert U (restoring B), and after that lands, opens nothing.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github();
        merge_pr(&hub, 10, Some("other-session"), "2026-10-29T12:00:10Z");
        let b = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), 10)
            .unwrap()
            .change;
        let revert = hub
            .make_commit(
                REMI,
                &hub.tree_at(TRUNK),
                &hub.branch_at(REMI, "main").unwrap(),
                "revert",
            )
            .unwrap();
        let branch = undo_branch(b, 1);
        hub.create_branch(REMI, &branch, &revert).unwrap();
        let marker = Marker {
            reverts: vec![b],
            asked: Asked::Change,
            reason: REASON.into(),
        };
        let body = format!("{REASON}\n\nSession: {SESSION}\n\n{}", marker.line());
        let u_pr = hub
            .open_pull(REMI, &branch, "main", "undo: #10", &body)
            .unwrap();
        land_pr_at(&hub, u_pr, "2026-10-29T12:00:20Z");
        let u = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), u_pr)
            .unwrap()
            .change;
        assert_eq!(
            store.ledger().change(u).unwrap().author.session.as_deref(),
            Some(SESSION)
        );

        let w = actor(&mut store, &hub, SESSION).unwrap();
        assert_eq!(w.undos.len(), 1);
        assert_eq!(w.undos[0].reverts, [u]);

        land_pr_at(&hub, w.undos[0].pr, "2026-10-29T12:00:30Z");
        ingest::pull(&mut store, &hub, &hub, &config(), &repo(), w.undos[0].pr).unwrap();
        assert_eq!(store.ledger().change(b).unwrap().status(), Kept::Landed);
        let err = actor(&mut store, &hub, SESSION).unwrap_err();
        assert!(
            matches!(*err.error, UndoError::NoneLanded(Asked::Actor { .. })),
            "{err}"
        );
    }

    // Case C: S lands A, bot lands U reverting A, then S lands W reverting U ->
    // `undo --actor S` MUST revert W, and once X reverts W and lands, opens nothing.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github();
        merge_pr(&hub, 10, Some(SESSION), "2026-10-29T12:00:10Z");
        let a = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), 10)
            .unwrap()
            .change;
        let u = undo(&mut store, &hub, &hub, &config(), a, REASON).unwrap();
        let u_after = land_pr_at(&hub, u.pr, "2026-10-29T12:00:20Z");
        ingest::pull(&mut store, &hub, &hub, &config(), &repo(), u.pr).unwrap();

        let u_before = store
            .ledger()
            .change(u.change)
            .unwrap()
            .landing
            .as_ref()
            .unwrap()
            .before
            .to_string();
        let revert = hub
            .make_commit(REMI, &hub.tree_at(&u_before), &u_after, "revert undo")
            .unwrap();
        let branch = undo_branch(u.change, 1);
        hub.create_branch(REMI, &branch, &revert).unwrap();
        let marker = Marker {
            reverts: vec![u.change],
            asked: Asked::Change,
            reason: REASON.into(),
        };
        let body = format!("{REASON}\n\nSession: {SESSION}\n\n{}", marker.line());
        let w_pr = hub
            .open_pull(REMI, &branch, "main", "undo: revert undo", &body)
            .unwrap();
        land_pr_at(&hub, w_pr, "2026-10-29T12:00:30Z");
        let w = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), w_pr)
            .unwrap()
            .change;
        assert_eq!(store.ledger().change(a).unwrap().status(), Kept::Landed);

        let x = actor(&mut store, &hub, SESSION).unwrap();
        assert_eq!(x.undos.len(), 1);
        assert_eq!(x.undos[0].reverts, [w]);
        land_pr_at(&hub, x.undos[0].pr, "2026-10-29T12:00:40Z");
        ingest::pull(&mut store, &hub, &hub, &config(), &repo(), x.undos[0].pr).unwrap();
        assert_eq!(store.ledger().change(a).unwrap().status(), Kept::Reverted);
        let err = actor(&mut store, &hub, SESSION).unwrap_err();
        assert!(
            matches!(*err.error, UndoError::NoneLanded(Asked::Actor { .. })),
            "{err}"
        );
    }
}

#[test]
fn delayed_sync_and_backfill_use_real_merge_time_and_order() {
    for mode in ["backfill", "delayed-sync", "out-of-order-pull"] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github();

        // Real trunk landing order: #10 (12:00:01) -> #12 (12:00:05) -> #11 (12:00:10).
        // #11 has a lower PR number than #12, so backfill (PR-number order) ingests #11 BEFORE #12!
        merge_pr(&hub, 10, None, "2026-10-29T12:00:01Z");
        merge_pr(&hub, 12, None, "2026-10-29T12:00:05Z");
        merge_pr(&hub, 11, None, "2026-10-29T12:00:10Z");
        // #11 built on #12: reverting in the wrong order [#12, #11] would conflict and split!
        hub.clash("#11", "#12");

        match mode {
            "backfill" => {
                ingest::backfill(&mut store, &hub, &hub, &config(), &repo()).unwrap();
            }
            "delayed-sync" => {
                let d = store.dir().to_owned();
                let gathered = ingest::gather(
                    &hub,
                    &hub,
                    &config(),
                    &repo(),
                    Some(&crate::cache::Cache::beside(&d)),
                    Some(store.ledger()),
                )
                .unwrap();
                ingest::sync(&mut store, &hub, &hub, gathered).unwrap();
            }
            _ => {
                for pr in [11, 10, 12] {
                    ingest::pull(&mut store, &hub, &hub, &config(), &repo(), pr).unwrap();
                }
            }
        }

        let id = |pr| store.ledger().by_pr(&repo(), pr).unwrap().id;
        let (c10, c11, c12) = (id(10), id(11), id(12));
        let cutoff = ts_ms("2026-10-29T12:00:03Z");

        let got = since(&mut store, &hub, cutoff).unwrap();
        assert_eq!(got.undos.len(), 1, "{mode}");
        // #10 merged before cutoff -> excluded despite being ingested after cutoff!
        // #11 landed after #12 -> newest-first is [#11, #12], cleanly reverting both!
        assert_eq!(got.undos[0].reverts, [c11, c12], "{mode}");
        assert!(got.undos[0].left.is_empty(), "{mode}: {:?}", got.undos[0]);
        assert_eq!(got.undos[0].how, How::Opened { conflicts: false }, "{mode}");
        assert_eq!(store.ledger().undo_of(c10), None, "{mode}");

        // Ledger validation must also refuse an undo `--since cutoff` targeting pre-cutoff #10.
        let bad = ChangeId::new().unwrap();
        store
            .record(Body::Observe {
                change: bad,
                repo: repo(),
                pr: 999,
                author: Actor {
                    kind: ActorKind::Bot,
                    login: STEWARD.into(),
                    id: None,
                    session: None,
                },
            })
            .unwrap();
        assert!(
            matches!(
                store.record(Body::Undo {
                    change: bad,
                    reverts: vec![c10],
                    asked: Asked::Since { since: cutoff },
                    reason: Some(REASON.into()),
                }),
                Err(StoreError::Invalid(Invalid::NotAsked(id))) if id == c10
            ),
            "{mode}"
        );
    }
}

#[test]
fn already_recorded_ledger_entries_use_real_merge_time_and_trunk_order() {
    // Sub-case 1: legacy ledger entries (no `landed_at` field) with misleading ingestion times:
    // #10 merged BEFORE cutoff (12:00:01) but ingested way AFTER cutoff;
    // #12 merged AFTER cutoff (12:00:05) and ingested late;
    // #11 merged LAST (12:00:10) but had a clock-skewed ingestion timestamp BEFORE cutoff!
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github();
        let t0 = TRUNK.to_owned();
        let t1 = merge_pr(&hub, 10, None, "2026-10-29T12:00:01Z");
        let t2 = merge_pr(&hub, 12, None, "2026-10-29T12:00:05Z");
        let t3 = merge_pr(&hub, 11, None, "2026-10-29T12:00:10Z");
        hub.clash("#11", "#12");

        let cutoff = ts_ms("2026-10-29T12:00:03Z");
        // Deliberately misleading legacy ingestion timestamps:
        let c10 = record_legacy_landing(&mut store, 10, None, &t0, &t1, cutoff + 50_000);
        let c11 = record_legacy_landing(&mut store, 11, None, &t2, &t3, cutoff - 50_000);
        let c12 = record_legacy_landing(&mut store, 12, None, &t1, &t2, cutoff + 60_000);

        let got = since(&mut store, &hub, cutoff).unwrap();
        assert_eq!(got.undos.len(), 1);
        assert_eq!(got.undos[0].reverts, [c11, c12]);
        assert!(got.undos[0].left.is_empty());
        assert_eq!(got.undos[0].how, How::Opened { conflicts: false });
        assert_eq!(store.ledger().undo_of(c10), None);

        // Must replay cleanly from the signed op log with no GitHub access.
        drop(store);
        let ops = conary_core::log::read(
            dir.path(),
            &SigningKey::from_bytes(&[5; 32]).verifying_key(),
            None,
        )
        .unwrap();
        let replayed = conary_core::Ledger::replay(&ops).unwrap();
        assert_eq!(replayed.undo_of(c11), Some(got.undos[0].change));
        assert_eq!(replayed.undo_of(c12), Some(got.undos[0].change));
        assert_eq!(replayed.undo_of(c10), None);
    }

    // Sub-case 2: legacy ledger where pre-cutoff P had op.at > cutoff, and U (reverts P) merged > cutoff.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github();
        let cutoff = ts_ms("2026-10-29T12:00:05Z");

        let t0 = TRUNK.to_owned();
        let t1 = merge_pr(&hub, 10, None, "2026-10-29T12:00:01Z");
        let p = record_legacy_landing(&mut store, 10, None, &t0, &t1, cutoff + 50_000);

        let u = undo(&mut store, &hub, &hub, &config(), p, REASON).unwrap();
        let t2 = land_pr_at(&hub, u.pr, "2026-10-29T12:00:10Z");
        // Record U's landing as a legacy op too.
        let rev = store.ledger().change(u.change).unwrap().current.unwrap();
        let land_u: Body = serde_json::from_value(json!({
            "op": "land",
            "change": u.change,
            "revision": rev,
            "before": t1,
            "after": t2,
            "by": {"kind": "status", "login": STEWARD},
        }))
        .unwrap();
        store.record_at(land_u, cutoff + 60_000).unwrap();

        let w = since(&mut store, &hub, cutoff).unwrap();
        assert_eq!(w.undos.len(), 1);
        assert_eq!(w.undos[0].reverts, [u.change]);
    }
}

#[test]
fn landings_sharing_a_timestamp_order_by_trunk_commit_order() {
    // Case A: contiguous landings sharing one exact timestamp, with newer PR having a lower number.
    for by_actor in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github();
        let same_second = "2026-10-29T12:00:05Z";
        let cutoff = ts_ms("2026-10-29T12:00:04Z");

        // #20 lands FIRST, #10 lands SECOND, both in the exact same second!
        merge_pr(&hub, 20, Some(SESSION), same_second);
        merge_pr(&hub, 10, Some(SESSION), same_second);
        hub.clash("#10", "#20");

        // Ingest #10 first so ingestion order is backwards too.
        let c10 = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), 10)
            .unwrap()
            .change;
        let c20 = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), 20)
            .unwrap()
            .change;

        let got = if by_actor {
            actor(&mut store, &hub, SESSION).unwrap()
        } else {
            since(&mut store, &hub, cutoff).unwrap()
        };
        assert_eq!(got.undos.len(), 1, "by_actor={by_actor}");
        assert_eq!(got.undos[0].reverts, [c10, c20], "by_actor={by_actor}");
        assert!(got.undos[0].left.is_empty(), "by_actor={by_actor}");
        assert_eq!(
            got.undos[0].how,
            How::Opened { conflicts: false },
            "by_actor={by_actor}"
        );
    }

    // Case B: landings sharing one exact timestamp separated by an outside commit on trunk.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let hub = github();
        let same_second = "2026-10-29T12:00:05Z";
        let cutoff = ts_ms("2026-10-29T12:00:04Z");

        let c20_sha = merge_pr(&hub, 20, Some(SESSION), same_second);
        // Outside commit on trunk between #20 and #10 (breaks the ledger's before->after chain).
        let outside = hub.add(&c20_sha, "outside");
        hub.set_branch(REMI, "main", &outside);
        merge_pr(&hub, 10, Some(SESSION), same_second);
        hub.clash("#10", "#20");

        let c10 = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), 10)
            .unwrap()
            .change;
        let c20 = ingest::pull(&mut store, &hub, &hub, &config(), &repo(), 20)
            .unwrap()
            .change;

        let got = since(&mut store, &hub, cutoff).unwrap();
        assert_eq!(got.undos.len(), 1);
        assert_eq!(got.undos[0].reverts, [c10, c20]);
        assert!(got.undos[0].left.is_empty());
        assert_eq!(got.undos[0].how, How::Opened { conflicts: false });
    }
}
