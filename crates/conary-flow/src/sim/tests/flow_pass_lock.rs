//! A flow pass that writes to the ledger holds its lock only while it
//! writes: a read of GitHub that hangs holds up no other writer, and what
//! the other writer recorded and anchored meanwhile is kept by both.
use super::flow_pass_case::{Case, REPO};
use crate::anchor;
use crate::api::Source;
use crate::sim::{Call, unblocked};
use conary_core::ChangeId;
use conary_core::log;
use conary_core::op::{Actor, ActorKind, Body};
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

const ANCHOR: &str = "conary-test/ledger";

/// Another repository's writer: open against the anchor, record its `pr`,
/// publish.
fn other_writer(dir: &Path, hub: &crate::sim::Hub, pr: u64) -> conary_core::OpId {
    let key = log::load_signing_key(&log::key_path(dir)).unwrap();
    let mut other = anchor::open(dir, key, hub, ANCHOR).unwrap();
    let id = other
        .store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: "conary-test/other".parse().unwrap(),
            pr,
            author: Actor {
                kind: ActorKind::Person,
                login: "someone".into(),
                id: None,
                session: None,
            },
        })
        .unwrap();
    other.publish(hub).unwrap();
    id
}

#[test]
fn a_pass_whose_read_hangs_holds_up_no_other_writer() {
    unblocked(120, || {
        let c = Case::new();
        let ledger = tempfile::tempdir().unwrap();
        let dir = ledger.path().to_owned();
        anchor::init(&dir, &log::key_path(&dir), &c.hub, ANCHOR).unwrap();
        let key = log::load_signing_key(&log::key_path(&dir)).unwrap();
        let mut anchored = anchor::open(&dir, key, &c.hub, ANCHOR).unwrap();
        // Two of the pass's reads of its PR hang, one before it records
        // anything and one after, while another repository's writer takes
        // the lock, records and moves the anchor.
        let wrote: Vec<Rc<Cell<Option<conary_core::OpId>>>> = vec![Rc::default(), Rc::default()];
        for (pr, (call, theirs)) in (1..).zip(
            [Call::FlowSnapshot, Call::FlowStage]
                .into_iter()
                .zip(&wrote),
        ) {
            let (theirs, at) = (Rc::clone(theirs), dir.clone());
            c.hub.race(call.repo(REPO).pr(3), move |hub| {
                theirs.set(Some(other_writer(&at, hub, pr)));
            });
        }
        let pass = crate::flow::Pass {
            config: &c.config,
            policy: &c.policy,
            root: c.dir.path(),
            launcher: &c.deferred,
            now: crate::flow::jobs::now(),
            dry_run: false,
            ledger: None,
        };
        pass.run(
            &c.hub,
            &REPO.parse().unwrap(),
            None,
            Some(&mut anchored.store),
        )
        .unwrap();
        anchored.publish(&c.hub).unwrap();

        // Both writers' ops are in the log, the pass's between the other's,
        // each chained on the one before, and the anchor names the log's
        // head.
        let public = log::load_public_key(&log::public_path(&log::key_path(&dir))).unwrap();
        let ops = log::read(&dir, &public, None).unwrap();
        let at: Vec<usize> = wrote
            .iter()
            .map(|w| {
                let theirs = w.get().expect("the other writer ran");
                ops.iter().position(|o| o.id == theirs).unwrap()
            })
            .collect();
        assert!(at[0] + 1 < at[1], "{at:?} of {}", ops.len());
        let head = log::Anchor {
            seq: ops.len(),
            op: ops.last().unwrap().id,
        };
        assert_eq!(
            anchor::verify(&dir, &public, &c.hub, ANCHOR).unwrap(),
            Some(head)
        );
        assert_eq!(anchored.store.head(), Some(head));
        let other = "conary-test/other".parse().unwrap();
        for pr in [1, 2] {
            assert!(anchored.store.ledger().by_pr(&other, pr).is_some());
        }
    });
}

/// A ledger of its own for `c`, set up and anchored, open for a pass.
pub(super) fn anchored(c: &Case) -> (tempfile::TempDir, anchor::Anchored) {
    let ledger = tempfile::tempdir().unwrap();
    let dir = ledger.path();
    anchor::init(dir, &log::key_path(dir), &c.hub, ANCHOR).unwrap();
    let key = log::load_signing_key(&log::key_path(dir)).unwrap();
    let anchored = anchor::open(dir, key, &c.hub, ANCHOR).unwrap();
    (ledger, anchored)
}

/// One pass of `c`, published after; the error its PR 3 met, if any.
pub(super) fn pass(c: &Case, anchored: &mut anchor::Anchored) -> Option<String> {
    let pass = crate::flow::Pass {
        config: &c.config,
        policy: &c.policy,
        root: c.dir.path(),
        launcher: &c.deferred,
        now: crate::flow::jobs::now(),
        dry_run: false,
        ledger: None,
    };
    let reports = pass
        .run(
            &c.hub,
            &REPO.parse().unwrap(),
            None,
            Some(&mut anchored.store),
        )
        .unwrap();
    anchored.publish(&c.hub).unwrap();
    reports
        .into_iter()
        .find(|r| r.pr == 3)
        .and_then(|r| r.error)
}

/// What the ledger at `dir`, replayed from its log, holds of PR 3: each op
/// about it by kind, in order, and its change as the ledger has it.
fn pr_3(dir: &Path) -> (Vec<String>, String) {
    let public = log::load_public_key(&log::public_path(&log::key_path(dir))).unwrap();
    let ledger = conary_core::reader::read(dir, &public).unwrap();
    let c = ledger.by_pr(&REPO.parse().unwrap(), 3).unwrap();
    let kinds = log::read(dir, &public, None)
        .unwrap()
        .iter()
        .map(|o| {
            let body = serde_json::to_value(&o.op.body).unwrap();
            body["op"].as_str().unwrap().to_owned()
        })
        .collect();
    let evidence: Vec<_> = c.evidence.iter().map(|e| (&e.check, &e.result)).collect();
    let classes: Vec<_> = c.classes.iter().map(|c| c.class).collect();
    let change = format!(
        "{:?} revisions {} evidence {evidence:?} classes {classes:?}",
        c.status(),
        c.revisions.len(),
    );
    (kinds, change)
}

/// Another writer, ingesting the case's PR 3 into the ledger at `dir` just
/// before the pass's next `call`: the ops it recorded, once it has.
fn race_pull_of_3(c: &Case, dir: &Path, call: crate::sim::On) -> Rc<Cell<Option<usize>>> {
    let wrote: Rc<Cell<Option<usize>>> = Rc::default();
    let (theirs, at) = (Rc::clone(&wrote), dir.to_owned());
    let settings = c.config.settings.clone();
    c.hub.race(call, move |hub| {
        let key = log::load_signing_key(&log::key_path(&at)).unwrap();
        let mut other = anchor::open(&at, key, hub, ANCHOR).unwrap();
        let config = crate::flow::ledger::config(&settings);
        let before = other.store.head().map_or(0, |h| h.seq);
        crate::ingest::pull(&mut other.store, hub, &config, &REPO.parse().unwrap(), 3).unwrap();
        other.publish(hub).unwrap();
        theirs.set(Some(other.store.head().map_or(0, |h| h.seq) - before));
    });
    wrote
}

/// PR 3 recorded by a pass, pushed to, then passed twice more, with another
/// writer ingesting it during the second pass when `race`: the error each
/// pass met on PR 3, and what the ledger holds of it.
fn pushed(race: bool) -> (Vec<Option<String>>, (Vec<String>, String)) {
    let c = Case::new();
    let (ledger, mut a) = anchored(&c);
    let mut errors = vec![pass(&c, &mut a)];
    c.hub.push(REPO, 3, &super::head(4));
    c.hub.refresh_flow(REPO, 3);
    c.good_ci(&super::head(4));
    let wrote =
        race.then(|| race_pull_of_3(&c, ledger.path(), Call::FlowSnapshot.repo(REPO).pr(3)));
    errors.push(pass(&c, &mut a));
    if let Some(wrote) = wrote {
        assert!(wrote.get().is_some_and(|n| n > 0), "{:?}", wrote.get());
    }
    errors.push(pass(&c, &mut a));
    (errors, pr_3(ledger.path()))
}

// PR 3 is already in the ledger when another writer records its new head
// while the pass reads it: the pass records only what's left, nothing
// twice, as it does with no other writer.
#[test]
fn a_pass_whose_new_head_another_writer_recorded_meanwhile_records_nothing_twice() {
    unblocked(120, || {
        let alone = pushed(false);
        assert_eq!(alone.0, [None, None, None]);
        assert_eq!(pushed(true), alone);
    });
}

// Another writer records the pass's own PR while the pass reads it: the
// pass, deciding from the ledger as it last wrote it, has its op refused,
// and that PR fails for the next pass, which reads what the other wrote
// and records the rest, nothing twice, as a pass with no other writer does.
#[test]
fn a_pass_whose_pr_another_writer_recorded_meanwhile_records_nothing_twice() {
    unblocked(120, || {
        let c = Case::new();
        let (alone, mut a) = anchored(&c);
        assert_eq!(pass(&c, &mut a), None);
        let (kinds, change) = pr_3(alone.path());

        let c = Case::new();
        let (raced, mut a) = anchored(&c);
        // Between the pass's read of the PR and its recording of it.
        let wrote = race_pull_of_3(&c, raced.path(), Call::MergeBase.repo(REPO));
        let refused = pass(&c, &mut a).expect("the pass's own op was refused");
        assert!(refused.contains("already in the ledger"), "{refused}");
        assert!(wrote.get().is_some_and(|n| n > 0), "{:?}", wrote.get());
        // What the other writer recorded, once, and nothing of the pass's.
        assert_eq!(kinds.last().map(String::as_str), Some("classify"));
        assert_eq!(pr_3(raced.path()).0, kinds[..kinds.len() - 1]);
        assert_eq!(pass(&c, &mut a), None);
        assert_eq!(pr_3(raced.path()), (kinds, change));
    });
}

/// Another writer raising the case's PR 3 to R2 in the ledger at `dir`, as
/// `cn class` records a raise (or a policy's R2, with no label), just before
/// the pass's first `call` once the pass has classified PR 3.
fn race_raise_of_3(c: &Case, dir: &Path, call: Call, label: bool) -> Rc<Cell<bool>> {
    let raised: Rc<Cell<bool>> = Rc::default();
    arm_raise(&c.hub, dir.to_owned(), call, label, Rc::clone(&raised));
    raised
}

fn arm_raise(
    hub: &crate::sim::Hub,
    at: std::path::PathBuf,
    call: Call,
    label: bool,
    raised: Rc<Cell<bool>>,
) {
    hub.race(call.repo(REPO), move |hub| {
        let public = log::load_public_key(&log::public_path(&log::key_path(&at))).unwrap();
        let classified = conary_core::reader::read(&at, &public)
            .unwrap()
            .by_pr(&REPO.parse().unwrap(), 3)
            .is_some_and(|c| !c.classes.is_empty());
        if !classified {
            return arm_raise(hub, at, call, label, raised);
        }
        let key = log::load_signing_key(&log::key_path(&at)).unwrap();
        let mut other = anchor::open(&at, key, hub, ANCHOR).unwrap();
        let change = other
            .store
            .ledger()
            .by_pr(&REPO.parse().unwrap(), 3)
            .unwrap();
        let said = change.classes.last().unwrap().clone();
        let body = Body::Classify {
            change: change.id,
            revision: said.revision,
            class: conary_core::Class::R2,
            because: Some("it's R2".into()),
            docs: false,
            policy: said.policy,
            raised: if label {
                vec![conary_core::policy::R2_LABEL.into()]
            } else {
                vec![]
            },
        };
        other.store.record(body).unwrap();
        other.publish(hub).unwrap();
        raised.set(true);
    });
}

// Another writer raises the pass's PR to R2 after the pass classified it and
// before it merges: the pass's last looks read the ledger as it stands, and
// from the last one to the merge it holds the lock, so it never merges on
// the class it read before and takes its permission back.
#[test]
fn a_pass_never_merges_a_pr_another_writer_raised_meanwhile() {
    unblocked(120, || {
        // Raised before the permission's last look, or after it and before
        // the merge.
        for (call, label) in [
            (Call::Statuses, true),
            (Call::CompareCommits, true),
            // R2 by a policy, so no label's raise says it.
            (Call::CompareCommits, false),
        ] {
            let c = Case::new();
            c.clean_review();
            let (ledger, mut a) = anchored(&c);
            let raised = race_raise_of_3(&c, ledger.path(), call, label);
            let error = pass(&c, &mut a);
            assert!(raised.get(), "{call:?}");
            assert!(error.is_some(), "{call:?}");
            assert_eq!(c.hub.merged(REPO, 3), None, "{call:?}: {error:?}");
            let settled = c
                .hub
                .statuses(REPO, &super::head(3))
                .unwrap()
                .into_iter()
                .find(|s| s.context == crate::flow::SETTLED)
                .unwrap();
            assert_ne!(settled.state, "success", "{call:?}");
        }
    });
}

/// The case's PR 3 pushed to head 4, and recorded so by another writer into
/// the ledger at `at`.
fn push_recorded_by_another(hub: &crate::sim::Hub, at: &Path, settings: &crate::flow::Settings) {
    hub.push(REPO, 3, &super::head(4));
    let key = log::load_signing_key(&log::key_path(at)).unwrap();
    let mut other = anchor::open(at, key, hub, ANCHOR).unwrap();
    let config = crate::flow::ledger::config(settings);
    crate::ingest::pull(&mut other.store, hub, &config, &REPO.parse().unwrap(), 3).unwrap();
    other.publish(hub).unwrap();
}

/// The heads the ledger at `dir` recorded of any PR, in order.
fn heads(dir: &Path) -> Vec<String> {
    let public = log::load_public_key(&log::public_path(&log::key_path(dir))).unwrap();
    log::read(dir, &public, None)
        .unwrap()
        .iter()
        .filter_map(|o| match &o.op.body {
            Body::Revision { head, .. } => Some(head.to_string()),
            _ => None,
        })
        .collect()
}

// A pass read PR 3 at head 3 to record it; while it reads the rest, the PR
// is pushed to and another writer records head 4. Head 3 is never recorded
// after it: the pass's op is refused and the next pass reads again.
#[test]
fn a_pass_never_records_a_pr_as_it_was_before_what_another_writer_recorded() {
    unblocked(120, || {
        // The first of the reads between the PR's and its recording, a middle
        // one, and one after that.
        for calls in [
            &[Call::MergeBase][..],
            &[Call::Timeline],
            &[Call::Timeline, Call::Reviews],
        ] {
            let c = Case::new();
            let (ledger, mut a) = anchored(&c);
            assert_eq!(pass(&c, &mut a), None);
            let raced: Rc<Cell<bool>> = Rc::default();
            let (theirs, at) = (Rc::clone(&raced), ledger.path().to_owned());
            let settings = c.config.settings.clone();
            let record = move |hub: &crate::sim::Hub| {
                push_recorded_by_another(hub, &at, &settings);
                theirs.set(true);
            };
            match *calls {
                [call] => c.hub.race(call.repo(REPO), record),
                [first, then] => c.hub.race(first.repo(REPO), move |hub| {
                    hub.race(then.repo(REPO), record)
                }),
                _ => unreachable!("one read, or one after another"),
            }
            let error = pass(&c, &mut a);
            assert!(raced.get(), "{calls:?}");
            let both = [super::head(3), super::head(4)];
            assert_eq!(heads(ledger.path()), both, "{calls:?}");
            let error = error.expect("the pass's older op was refused");
            assert!(error.contains("read it again"), "{calls:?}: {error}");
            c.hub.refresh_flow(REPO, 3);
            c.good_ci(&super::head(4));
            assert_eq!(pass(&c, &mut a), None, "{calls:?}");
            assert_eq!(heads(ledger.path()), both, "{calls:?}");
        }
    });
}

// Another writer seats the pass's PR after the pass's last write: the step at
// the pass's end reads the train as it stands under the lock it lands under,
// so who's seated, and whose failed decision keeps it from stepping, is
// never read from before.
#[test]
fn a_passs_step_reads_the_train_as_it_stands() {
    unblocked(120, || {
        let mut c = Case::new();
        c.config.settings.train = true;
        let (ledger, mut a) = anchored(&c);
        let at = ledger.path().to_owned();
        let settings = c.config.settings.clone();
        // The pass waits for a review: the read in its scope's look after it
        // staged the PR follows the store's last catch-up, and nothing is
        // recorded after it.
        let seat = move |hub: &crate::sim::Hub| {
            let key = log::load_signing_key(&log::key_path(&at)).unwrap();
            let mut other = anchor::open(&at, key, hub, ANCHOR).unwrap();
            let config = crate::flow::ledger::config(&settings);
            let joined = crate::train::join(
                &mut other.store,
                hub,
                hub,
                &config,
                &REPO.parse().unwrap(),
                3,
                &super::head(3),
                &[],
                &conary_core::Policy::parse(b"{}").unwrap(),
                None,
            )
            .unwrap();
            assert_eq!(joined, crate::train::Joined::Joined);
            other.publish(hub).unwrap();
        };
        c.hub.race(Call::FlowStage.repo(REPO), move |hub| {
            hub.race(Call::FlowSnapshot.repo(REPO), seat)
        });
        assert_eq!(pass(&c, &mut a), None);
        let train = a.store.ledger().train(&REPO.parse().unwrap()).unwrap();
        assert!(train.in_flight().is_some(), "the step missed the PR seated");
    });
}

// A flow pass's train step (`flow/train.rs`) holds its repository's train lock,
// not the ledger-wide writer lock: another repository's writer records and
// moves the anchor freely during the step's GitHub reads and merges.
#[test]
fn a_passs_train_step_holds_up_no_other_repositorys_writer() {
    unblocked(120, || {
        const GATE: &str = "fresh / check";
        let mut c = Case::new();
        c.clean_review();
        c.config.settings.train = true;
        c.config.evidence.as_mut().unwrap().require = vec![GATE.into()];
        let (ledger, mut a) = anchored(&c);
        assert_eq!(pass(&c, &mut a), None);
        let commit = {
            let repo: conary_core::op::Repo = REPO.parse().unwrap();
            let ledger = a.store.ledger();
            let id = ledger
                .train(&repo)
                .and_then(|t| t.in_flight())
                .expect("first pass built a candidate");
            ledger.candidate(id).unwrap().commit.to_string()
        };
        c.hub.ci(&commit, &[(GATE, "success")]);
        for run in c.hub.checks_on(&commit) {
            c.hub.forget_artifacts(Some(run.id));
            c.attest_run(&commit, run.id, None);
        }

        let wrote: Vec<Rc<Cell<Option<conary_core::OpId>>>> = vec![Rc::default(), Rc::default()];
        for (pr, (call, theirs)) in
            (1u64..).zip([Call::DefaultBranch, Call::Land].into_iter().zip(&wrote))
        {
            let (theirs, at) = (Rc::clone(theirs), ledger.path().to_owned());
            c.hub.race(call.repo(REPO), move |hub| {
                theirs.set(Some(other_writer(&at, hub, pr)));
            });
        }

        assert_eq!(pass(&c, &mut a), None);
        assert!(c.hub.merged(REPO, 3).is_some(), "PR 3 landed");
        for w in &wrote {
            assert!(
                w.get().is_some(),
                "other repository's writer ran during step"
            );
        }
        let other: conary_core::op::Repo = "conary-test/other".parse().unwrap();
        a.store.refresh().unwrap();
        for pr in [1, 2] {
            assert!(a.store.ledger().by_pr(&other, pr).is_some());
        }
        let public =
            log::load_public_key(&log::public_path(&log::key_path(ledger.path()))).unwrap();
        assert_eq!(
            anchor::verify(ledger.path(), &public, &c.hub, ANCHOR).unwrap(),
            a.store.head()
        );
    });
}

// A newer-policy R2 classification recorded for a PR seated in a mixed
// candidate before its merge in a flow pass's train step reseats it alone
// instead of landing it in the mixed candidate.
#[test]
fn a_passs_train_step_does_not_land_a_pr_classed_r2_by_a_newer_policy_before_merge() {
    unblocked(120, || {
        const GATE: &str = "fresh / check";
        let mut c = Case::new();
        c.clean_review();
        c.config.settings.train = true;
        c.config.evidence.as_mut().unwrap().require = vec![GATE.into()];
        let (ledger, mut a) = anchored(&c);
        assert_eq!(pass(&c, &mut a), None);
        let repo: conary_core::op::Repo = REPO.parse().unwrap();
        let commit = {
            let ledger = a.store.ledger();
            let id = ledger
                .train(&repo)
                .and_then(|t| t.in_flight())
                .expect("first pass built a candidate");
            assert!(!ledger.candidate(id).unwrap().alone);
            ledger.candidate(id).unwrap().commit.to_string()
        };
        c.hub.ci(&commit, &[(GATE, "success")]);
        for run in c.hub.checks_on(&commit) {
            c.hub.forget_artifacts(Some(run.id));
            c.attest_run(&commit, run.id, None);
        }

        // Fire inside `train::step`'s `land_next` (after `Call::DefaultBranch`
        // and `land_next`'s initial `below_class` check, right before
        // `before_land` / `forge.land`).
        let raised: Rc<Cell<bool>> = Rc::default();
        let (at, flag) = (ledger.path().to_owned(), Rc::clone(&raised));
        c.hub.race(Call::DefaultBranch.repo(REPO), move |hub| {
            arm_raise(hub, at, Call::CompareCommits, false, flag);
        });
        assert_eq!(pass(&c, &mut a), None);
        assert!(raised.get(), "newer-policy R2 classification ran");
        assert_eq!(
            c.hub.merged(REPO, 3),
            None,
            "PR 3 merged in a non-alone candidate after R2 class upgrade"
        );
        a.store.refresh().unwrap();
        let next_id = a
            .store
            .ledger()
            .train(&repo)
            .and_then(|t| t.in_flight())
            .expect("PR 3 was rebuilt alone");
        assert!(a.store.ledger().candidate(next_id).unwrap().alone);
    });
}

/// How the ledger at `dir` says trunk moved to `after`, each time it does.
pub(super) fn moves(dir: &Path, after: &str) -> Vec<&'static str> {
    let public = log::load_public_key(&log::public_path(&log::key_path(dir))).unwrap();
    log::read(dir, &public, None)
        .unwrap()
        .iter()
        .filter_map(|o| match &o.op.body {
            Body::Land { after: to, .. } if to.to_string() == after => Some("land"),
            Body::Outside { after: to, .. } if to.to_string() == after => Some("outside"),
            _ => None,
        })
        .collect()
}

// PR 3, never settled, is merged by hand. Another writer records that merge
// as a landing (one that trusts another steward login, say) while the pass is
// judging it outside: the landing stands alone.
#[test]
fn a_pass_never_records_outside_where_another_writer_recorded_a_land() {
    unblocked(120, || {
        let c = Case::new();
        let (ledger, mut a) = anchored(&c);
        assert_eq!(pass(&c, &mut a), None);

        let after: Rc<RefCell<Option<String>>> = Rc::default();
        let (merged, at) = (Rc::clone(&after), ledger.path().to_owned());
        // Merged before the pass reads it to record it, and recorded while
        // the pass reads the merge's commit.
        c.hub.race(Call::FlowSnapshot.repo(REPO).pr(3), move |hub| {
            hub.race(Call::Pull.repo(REPO).pr(3), move |hub| {
                let base = hub.pull_json(REPO, 3)["base"]["ref"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let before = hub.branch_at(REPO, &base).unwrap();
                let message = crate::train::Message::new("by hand", 3, []);
                let sha = hub.squash(REPO, 3, &super::head(3), &message).unwrap();
                *merged.borrow_mut() = Some(sha.clone());
                hub.race(Call::CommitPulls.repo(REPO), move |hub| {
                    let key = log::load_signing_key(&log::key_path(&at)).unwrap();
                    let mut other = anchor::open(&at, key, hub, ANCHOR).unwrap();
                    let change = other
                        .store
                        .ledger()
                        .by_pr(&REPO.parse().unwrap(), 3)
                        .unwrap();
                    let body = Body::Land {
                        change: change.id,
                        revision: change.revisions.last().unwrap().id,
                        before: before.parse().unwrap(),
                        after: sha.parse().unwrap(),
                        by: conary_core::op::Authority::Status {
                            login: "another-steward[bot]".into(),
                            id: None,
                        },
                        landed_at: None,
                    };
                    other.store.record(body).unwrap();
                    other.publish(hub).unwrap();
                });
            });
        });
        let error = pass(&c, &mut a);
        let after = after.borrow().clone().expect("PR 3 was merged");
        assert_eq!(moves(ledger.path(), &after), ["land"], "{error:?}");
        let error = error.expect("the pass's outside was refused");
        assert!(error.contains("read it again"), "{error}");
        assert_eq!(pass(&c, &mut a), None);
        assert_eq!(moves(ledger.path(), &after), ["land"]);
    });
}

// The other order: another writer records a merge outside, and stops before
// it closes the change, while the pass is judging that merge a landing. The
// violation stands alone.
#[test]
fn a_pass_never_records_a_land_where_another_writer_recorded_outside() {
    unblocked(120, || {
        let c = Case::new();
        let (ledger, mut a) = anchored(&c);
        assert_eq!(pass(&c, &mut a), None);

        let after: Rc<RefCell<Option<String>>> = Rc::default();
        let (merged, at) = (Rc::clone(&after), ledger.path().to_owned());
        c.hub.race(Call::FlowSnapshot.repo(REPO).pr(3), move |hub| {
            hub.race(Call::Pull.repo(REPO).pr(3), move |hub| {
                let sha = hub.steward_lands(REPO, 3);
                *merged.borrow_mut() = Some(sha.clone());
                hub.race(Call::CommitPulls.repo(REPO), move |hub| {
                    let key = log::load_signing_key(&log::key_path(&at)).unwrap();
                    let mut other = anchor::open(&at, key, hub, ANCHOR).unwrap();
                    let body = Body::Outside {
                        repo: REPO.parse().unwrap(),
                        before: None,
                        after: sha.parse().unwrap(),
                    };
                    other.store.record(body).unwrap();
                    other.publish(hub).unwrap();
                });
            });
        });
        let error = pass(&c, &mut a);
        let after = after.borrow().clone().expect("PR 3 was merged");
        assert_eq!(moves(ledger.path(), &after), ["outside"], "{error:?}");
        let error = error.expect("the pass's land was refused");
        assert!(error.contains("read it again"), "{error}");
        assert_eq!(pass(&c, &mut a), None);
        assert_eq!(moves(ledger.path(), &after), ["outside"]);
    });
}

fn runtime_for_case(
    c: &Case,
    anchor_repo: Option<&str>,
) -> (crate::events::Runtime, std::sync::Arc<crate::events::Queue>) {
    let root = c.dir.path();
    let flow_path = root.join("flow.json");
    let policy_path = root.join("policy.json");
    let secret_path = root.join("secret");
    std::fs::write(&flow_path, serde_json::to_vec(&c.config).unwrap()).unwrap();
    std::fs::write(&policy_path, b"{}").unwrap();
    std::fs::write(&secret_path, b"s").unwrap();
    let runtime = crate::events::Runtime {
        listen: "127.0.0.1:0".parse().unwrap(),
        secret_path,
        repos: vec![REPO.parse().unwrap()],
        data: root.to_path_buf(),
        flow_config: crate::events::FlowConfig::One(flow_path),
        policy: policy_path,
        token_command: "true".into(),
        anchor_repo: anchor_repo.map(str::to_owned),
        worker: "/nonexistent".into(),
        api: "http://127.0.0.1:1".into(),
    };
    let queue = std::sync::Arc::new(crate::events::Queue::open(root).unwrap());
    (runtime, queue)
}

// A read-only runtime pass (an empty repo, or an already-classified PR waiting
// on review) reads a lock-free `Kept` snapshot and never acquires the ledger's
// exclusive writer lock or fetches the anchor ref.
#[test]
fn a_read_only_runtime_pass_never_takes_the_ledger_writer_lock() {
    // Subcase A: repository with 0 open PRs and `anchor_repo` set.
    unblocked(120, || {
        let mut c = Case::new();
        c.config.settings.train = true;
        c.hub
            .edit_pull(REPO, 3, |p| p["state"] = serde_json::json!("closed"));
        let ledger = tempfile::tempdir().unwrap();
        let ledger_dir = ledger.path().to_owned();
        anchor::init(&ledger_dir, &log::key_path(&ledger_dir), &c.hub, ANCHOR).unwrap();
        let refs_before = c.hub.count(Call::Ref);
        let sets_before = c.hub.count(Call::SetRef);

        // Hold the exclusive ledger writer lock across the entire pass.
        let _held = log::Lock::take(&ledger_dir).unwrap();
        let (runtime, queue) = runtime_for_case(&c, Some(ANCHOR));
        let kept = conary_core::Kept::new(&ledger_dir);
        let reports = runtime
            .pass_with_github(
                &c.hub,
                &kept,
                &crate::events::Work { repo: REPO.into() },
                &queue,
            )
            .unwrap();
        assert!(reports.is_empty(), "{reports:?}");
        assert_eq!(c.hub.count(Call::Ref), refs_before);
        assert_eq!(c.hub.count(Call::SetRef), sets_before);
    });

    // Subcase B: open PR #3 already observed and classified, waiting on review.
    unblocked(120, || {
        let c = Case::new();
        let ledger = tempfile::tempdir().unwrap();
        let ledger_dir = ledger.path().to_owned();
        anchor::init(&ledger_dir, &log::key_path(&ledger_dir), &c.hub, ANCHOR).unwrap();
        let (runtime, queue) = runtime_for_case(&c, Some(ANCHOR));
        let kept = conary_core::Kept::new(&ledger_dir);
        let first = runtime
            .pass_with_github(
                &c.hub,
                &kept,
                &crate::events::Work { repo: REPO.into() },
                &queue,
            )
            .unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].error, None, "{first:?}");

        let refs_before = c.hub.count(Call::Ref);
        let sets_before = c.hub.count(Call::SetRef);
        // Hold the exclusive ledger writer lock across the second (read-only) pass.
        let _held = log::Lock::take(&ledger_dir).unwrap();
        let second = runtime
            .pass_with_github(
                &c.hub,
                &kept,
                &crate::events::Work { repo: REPO.into() },
                &queue,
            )
            .unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].error, None, "{second:?}");
        assert_eq!(c.hub.count(Call::Ref), refs_before);
        assert_eq!(c.hub.count(Call::SetRef), sets_before);
    });
}

// A runtime pass gathers from GitHub against a lock-free `Kept` snapshot,
// never blocking concurrent writers during network reads, acquires
// `open_anchored` only on demand for ledger mutations, and still rejects a
// direct merge when another writer raises the PR (with or without a label)
// before the merge hold.
#[test]
fn a_runtime_pass_does_not_block_concurrent_writers_and_catches_concurrent_raises() {
    // Part A: concurrent writers run unblocked during `Pulls`, `FlowSnapshot`,
    // and `FlowStage` network calls, and `open_anchored` has not run yet when
    // `Pulls` / `FlowSnapshot` fire.
    unblocked(120, || {
        let c = Case::new();
        let ledger = tempfile::tempdir().unwrap();
        let ledger_dir = ledger.path().to_owned();
        anchor::init(&ledger_dir, &log::key_path(&ledger_dir), &c.hub, ANCHOR).unwrap();
        let refs_at_init = c.hub.count(Call::Ref);
        let refs_at_pulls: Rc<Cell<Option<usize>>> = Rc::default();
        let refs_at_snapshot: Rc<Cell<Option<usize>>> = Rc::default();
        let wrote: Vec<Rc<Cell<Option<conary_core::OpId>>>> =
            vec![Rc::default(), Rc::default(), Rc::default()];

        {
            let (theirs, at, seen_refs) = (
                Rc::clone(&wrote[0]),
                ledger_dir.clone(),
                Rc::clone(&refs_at_pulls),
            );
            c.hub.race(Call::Pulls.repo(REPO), move |hub| {
                seen_refs.set(Some(hub.count(Call::Ref)));
                theirs.set(Some(other_writer(&at, hub, 1)));
            });
        }
        {
            let (theirs, at, seen_refs) = (
                Rc::clone(&wrote[1]),
                ledger_dir.clone(),
                Rc::clone(&refs_at_snapshot),
            );
            c.hub.race(Call::FlowSnapshot.repo(REPO).pr(3), move |hub| {
                seen_refs.set(Some(hub.count(Call::Ref)));
                theirs.set(Some(other_writer(&at, hub, 2)));
            });
        }
        {
            let (theirs, at) = (Rc::clone(&wrote[2]), ledger_dir.clone());
            c.hub.race(Call::FlowStage.repo(REPO).pr(3), move |hub| {
                theirs.set(Some(other_writer(&at, hub, 3)));
            });
        }

        let (runtime, queue) = runtime_for_case(&c, Some(ANCHOR));
        let kept = conary_core::Kept::new(&ledger_dir);
        let reports = runtime
            .pass_with_github(
                &c.hub,
                &kept,
                &crate::events::Work { repo: REPO.into() },
                &queue,
            )
            .unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].error, None, "{reports:?}");
        // Neither `Pulls` nor `FlowSnapshot` triggered `open_anchored` before
        // `other_writer` ran (note `other_writer` at `Pulls` called `Ref` twice).
        assert_eq!(refs_at_pulls.get(), Some(refs_at_init));
        assert!(refs_at_snapshot.get().is_some());

        let public = log::load_public_key(&log::public_path(&log::key_path(&ledger_dir))).unwrap();
        let ops = log::read(&ledger_dir, &public, None).unwrap();
        let positions: Vec<usize> = wrote
            .iter()
            .map(|w| {
                let id = w.get().expect("concurrent writer ran during network read");
                ops.iter().position(|o| o.id == id).unwrap()
            })
            .collect();
        // Pass's classify ops landed between `FlowSnapshot` (pos[1]) and `FlowStage` (pos[2]).
        assert!(
            positions[0] < positions[1] && positions[1] + 1 < positions[2],
            "{positions:?} of {}",
            ops.len()
        );
        let head = log::Anchor {
            seq: ops.len(),
            op: ops.last().unwrap().id,
        };
        assert_eq!(
            anchor::verify(&ledger_dir, &public, &c.hub, ANCHOR).unwrap(),
            Some(head)
        );
    });

    // Part B: another writer raises PR 3 to R2 (labelled or policy-only)
    // between `classify` and `Step::Merge` under `Runtime::pass_with_github`:
    // the pass catches it via lock-free `Kept` reads and `observed_last` and
    // never merges.
    unblocked(120, || {
        for (call, label) in [
            (Call::Statuses, true),
            (Call::CompareCommits, true),
            (Call::CompareCommits, false),
        ] {
            let c = Case::new();
            c.clean_review();
            let ledger = tempfile::tempdir().unwrap();
            let ledger_dir = ledger.path().to_owned();
            anchor::init(&ledger_dir, &log::key_path(&ledger_dir), &c.hub, ANCHOR).unwrap();
            let raised = race_raise_of_3(&c, &ledger_dir, call, label);
            let (runtime, queue) = runtime_for_case(&c, Some(ANCHOR));
            let kept = conary_core::Kept::new(&ledger_dir);
            let reports = runtime
                .pass_with_github(
                    &c.hub,
                    &kept,
                    &crate::events::Work { repo: REPO.into() },
                    &queue,
                )
                .unwrap();
            let error = reports
                .into_iter()
                .find(|r| r.pr == 3)
                .and_then(|r| r.error);
            assert!(raised.get(), "{call:?} label={label}");
            assert!(error.is_some(), "{call:?} label={label}");
            assert_eq!(c.hub.merged(REPO, 3), None, "{call:?}: {error:?}");
            let settled = c
                .hub
                .statuses(REPO, &super::head(3))
                .unwrap()
                .into_iter()
                .find(|s| s.context == crate::flow::SETTLED)
                .unwrap();
            assert_ne!(settled.state, "success", "{call:?} label={label}");
        }
    });
}

// Post-`classify` degradation writes in `OnDemand` mode refuse as overtaken
// when another writer appends an op for `(repo, pr)` after `classify`, without
// mutating the ledger or advancing `observed_last` (so a policy-only R2 raise
// still cannot bypass `Step::Merge`). Here the write clears an earlier
// `Reading::Pause` degradation after `evidence::authorize`, and the other
// writer classes the PR R2 by policy alone between `classify` and that write.
// `flow/pass/access/tests.rs` covers the write itself: a new head, a
// degraded read, and a writer between the store's open and the write.
#[test]
fn a_runtime_pass_refuses_post_classify_degraded_writes_when_overtaken() {
    unblocked(120, || {
        let c = Case::new();
        let ledger = tempfile::tempdir().unwrap();
        let ledger_dir = ledger.path().to_owned();
        anchor::init(&ledger_dir, &log::key_path(&ledger_dir), &c.hub, ANCHOR).unwrap();
        let (runtime, queue) = runtime_for_case(&c, Some(ANCHOR));
        let kept = conary_core::Kept::new(&ledger_dir);

        // First pass classifies PR #3 (no clean review yet, so it waits).
        let first = runtime
            .pass_with_github(
                &c.hub,
                &kept,
                &crate::events::Work { repo: REPO.into() },
                &queue,
            )
            .unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].error, None, "{first:?}");

        // Seed an active `Reading::Pause` degradation on PR #3's current revision
        // so `pass.rs:545` (not `pass.rs:388`) will want to record `Body::Restored`.
        let key = log::load_signing_key(&log::key_path(&ledger_dir)).unwrap();
        let public = log::load_public_key(&log::public_path(&log::key_path(&ledger_dir))).unwrap();
        let mut anchored = anchor::open(&ledger_dir, key, &c.hub, ANCHOR).unwrap();
        let change = anchored
            .store
            .ledger()
            .by_pr(&REPO.parse().unwrap(), 3)
            .unwrap();
        let change_id = change.id;
        let rev_id = change.current.unwrap();
        anchored
            .store
            .record(Body::Degraded {
                change: change_id,
                revision: rev_id,
                what: crate::flow::Degraded::Read {
                    read: crate::flow::Reading::Pause,
                },
                why: "prior".into(),
            })
            .unwrap();
        anchored.publish(&c.hub).unwrap();
        kept.keep(anchored.store);

        // Now give PR #3 a clean review and race a policy-only R2 raise on the
        // second `Call::CheckRuns` (inside `evidence::authorize`, after
        // `classify` and before `pass.rs:545`; the first `CheckRuns` is in
        // `gather` before `classify`).
        c.clean_review();
        let raised: Rc<Cell<bool>> = Rc::default();
        let checks_seen = Rc::new(Cell::new(0usize));
        fn arm_second_check_runs(
            hub: &crate::sim::Hub,
            at: std::path::PathBuf,
            raised_flag: Rc<Cell<bool>>,
            seen: Rc<Cell<usize>>,
        ) {
            hub.race(Call::CheckRuns.repo(REPO), move |hub| {
                let n = seen.get() + 1;
                seen.set(n);
                if n < 3 {
                    return arm_second_check_runs(hub, at, raised_flag, seen);
                }
                let key = log::load_signing_key(&log::key_path(&at)).unwrap();
                let mut other = anchor::open(&at, key, hub, ANCHOR).unwrap();
                let change = other
                    .store
                    .ledger()
                    .by_pr(&REPO.parse().unwrap(), 3)
                    .unwrap();
                let said = change.classes.last().unwrap().clone();
                other
                    .store
                    .record(Body::Classify {
                        change: change.id,
                        revision: said.revision,
                        class: conary_core::Class::R2,
                        because: Some("it's R2".into()),
                        docs: false,
                        policy: said.policy,
                        raised: vec![],
                    })
                    .unwrap();
                other.publish(hub).unwrap();
                raised_flag.set(true);
            });
        }
        arm_second_check_runs(
            &c.hub,
            ledger_dir.clone(),
            Rc::clone(&raised),
            Rc::clone(&checks_seen),
        );
        let reports = runtime
            .pass_with_github(
                &c.hub,
                &kept,
                &crate::events::Work { repo: REPO.into() },
                &queue,
            )
            .unwrap();
        assert!(raised.get(), "concurrent policy-only R2 raise ran");
        let error = reports
            .into_iter()
            .find(|r| r.pr == 3)
            .and_then(|r| r.error);
        // The refused write left the op the pass decided on observed, so
        // the merge's own look under its hold refuses too: that refusal is
        // the PR's error, after the write's.
        assert!(
            error.as_deref().is_some_and(
                |e| e.contains("another writer recorded about the PR before its merge")
            ),
            "expected the merge refused, got {error:?}"
        );
        assert_eq!(c.hub.merged(REPO, 3), None, "R2 PR must not merge");

        let ops = log::read(&ledger_dir, &public, None).unwrap();
        assert!(
            !ops.iter()
                .any(|o| matches!(o.op.body, Body::Restored { .. })),
            "overtaken record_degraded must not write Body::Restored"
        );
    });
}

// Unpublished ledger ops left behind by a failed `anchored.publish` in
// `Runtime::pass_with_github` are detected lock-free and flushed on the next
// non-rate-limited pass even when no new ledger write is needed.
#[test]
fn a_runtime_pass_flushes_unpublished_ops_on_recovery() {
    unblocked(120, || {
        let c = Case::new();
        let ledger = tempfile::tempdir().unwrap();
        let ledger_dir = ledger.path().to_owned();
        anchor::init(&ledger_dir, &log::key_path(&ledger_dir), &c.hub, ANCHOR).unwrap();
        let (runtime, queue) = runtime_for_case(&c, Some(ANCHOR));
        let kept = conary_core::Kept::new(&ledger_dir);

        // Fail `SetRef` during the first pass so `classify` appends ops to
        // `ops.jsonl` while `anchored.publish` fails.
        c.hub.fail(Call::SetRef.repo(ANCHOR));
        let err = runtime
            .pass_with_github(
                &c.hub,
                &kept,
                &crate::events::Work { repo: REPO.into() },
                &queue,
            )
            .unwrap_err();
        let _ = err;

        let public = log::load_public_key(&log::public_path(&log::key_path(&ledger_dir))).unwrap();
        let head = kept.read(&public).unwrap().head().expect("ops appended");
        let saved = log::load_anchor(&ledger_dir).unwrap();
        assert_ne!(saved.map(|a| a.op), Some(head));

        // Second pass: PR #3 is already classified, so `pass.run_anchored`
        // makes no new writes, yet `pass_with` flushes the unpublished ops.
        c.hub.heal(Call::SetRef);
        let second = runtime
            .pass_with_github(
                &c.hub,
                &kept,
                &crate::events::Work { repo: REPO.into() },
                &queue,
            )
            .unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].error, None, "{second:?}");

        let ops = log::read(&ledger_dir, &public, None).unwrap();
        let expected = log::Anchor {
            seq: ops.len(),
            op: head,
        };
        assert_eq!(
            anchor::verify(&ledger_dir, &public, &c.hub, ANCHOR).unwrap(),
            Some(expected)
        );

        // Third pass: now in sync, it does not take the ledger writer lock.
        let _held = log::Lock::take(&ledger_dir).unwrap();
        let third = runtime
            .pass_with_github(
                &c.hub,
                &kept,
                &crate::events::Work { repo: REPO.into() },
                &queue,
            )
            .unwrap();
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].error, None, "{third:?}");
    });
}

/// The ledger's head, ahead of the anchor saved beside it: ops appended and
/// not yet published.
pub(super) fn ahead(dir: &Path, kept: &conary_core::Kept) -> conary_core::OpId {
    let public = log::load_public_key(&log::public_path(&log::key_path(dir))).unwrap();
    let head = kept.read(&public).unwrap().head().expect("ops appended");
    let saved = log::load_anchor(dir).unwrap();
    assert_ne!(saved.map(|a| a.op), Some(head));
    head
}

/// The anchor on GitHub names `head`, the log's last op.
pub(super) fn published(
    dir: &Path,
    hub: &crate::sim::Hub,
    anchor_repo: &str,
    head: conary_core::OpId,
) {
    let public = log::load_public_key(&log::public_path(&log::key_path(dir))).unwrap();
    let ops = log::read(dir, &public, None).unwrap();
    assert_eq!(ops.last().map(|o| o.id), Some(head));
    assert_eq!(
        anchor::verify(dir, &public, hub, anchor_repo).unwrap(),
        Some(log::Anchor {
            seq: ops.len(),
            op: head,
        })
    );
}

// A pass whose publish meets GitHub's limit leaves its ops ahead of the
// anchor. A pass still limited stops at its first read and opens no ledger;
// the next one past the limit publishes them, though it writes nothing and
// fails otherwise; and one in step with the anchor takes no lock.
#[test]
fn a_limited_pass_leaves_its_ops_for_the_next_unlimited_pass_to_publish() {
    unblocked(120, || {
        let c = Case::new();
        let ledger = tempfile::tempdir().unwrap();
        let dir = ledger.path().to_owned();
        anchor::init(&dir, &log::key_path(&dir), &c.hub, ANCHOR).unwrap();
        let (runtime, queue) = runtime_for_case(&c, Some(ANCHOR));
        let kept = conary_core::Kept::new(&dir);
        let work = crate::events::Work { repo: REPO.into() };

        c.hub.limit(Call::SetRef.repo(ANCHOR), Some(60));
        runtime
            .pass_with_github(&c.hub, &kept, &work, &queue)
            .unwrap_err();
        assert!(crate::flow::Read::limited(&c.hub).is_some());
        let head = ahead(&dir, &kept);

        // Still limited: the lock held here would hold up any open.
        c.hub.heal(Call::SetRef);
        c.hub.limit(Call::Pulls, Some(60));
        c.hub.new_pass();
        {
            let _held = log::Lock::take(&dir).unwrap();
            runtime
                .pass_with_github(&c.hub, &kept, &work, &queue)
                .unwrap_err();
            assert!(crate::flow::Read::limited(&c.hub).is_some());
        }
        assert_eq!(ahead(&dir, &kept), head);

        // Past the limit, a pass that fails on its own still publishes.
        c.hub.heal(Call::Pulls);
        c.hub.new_pass();
        c.hub.fail(Call::Pulls);
        runtime
            .pass_with_github(&c.hub, &kept, &work, &queue)
            .unwrap_err();
        assert!(crate::flow::Read::limited(&c.hub).is_none());
        published(&dir, &c.hub, ANCHOR, head);

        // In step with the anchor: no lock, and nothing more to publish.
        c.hub.heal(Call::Pulls);
        let _held = log::Lock::take(&dir).unwrap();
        let reports = runtime
            .pass_with_github(&c.hub, &kept, &work, &queue)
            .unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].error, None, "{reports:?}");
        published(&dir, &c.hub, ANCHOR, head);
    });
}
