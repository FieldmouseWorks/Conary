use ed25519_dalek::SigningKey;

use super::same_task;
use crate::id::ChangeId;
use crate::ledger::Invalid;
use crate::log::{Lock, OpLog};
use crate::op::{Actor, ActorKind, Body};
use crate::store::{Store, StoreError, now};

fn key() -> SigningKey {
    SigningKey::from_bytes(&[3; 32])
}

fn observe(store: &mut Store) -> ChangeId {
    let change = ChangeId::new().unwrap();
    store
        .record(Body::Observe {
            change,
            repo: "FieldmouseWorks/burrow".parse().unwrap(),
            pr: 9,
            author: Actor {
                kind: ActorKind::Agent,
                login: "author".into(),
                id: None,
                session: None,
            },
        })
        .unwrap();
    change
}

fn intent(change: ChangeId, body: &str, task: &str) -> Body {
    Body::Intent {
        change,
        summary: "area: a plain sentence".into(),
        body: body.into(),
        task: Some(task.into()),
    }
}

fn some(t: &str) -> Option<String> {
    Some(t.into())
}

#[test]
fn a_task_differing_only_in_its_repositorys_case_is_the_same_work() {
    assert!(same_task(
        &some("FieldmouseWorks/burrow#61"),
        &some("fieldmouseworks/burrow#61")
    ));
    assert!(same_task(&None, &None));
    for (a, b) in [
        // Another issue, another repository, the number spelled otherwise.
        ("fieldmouseworks/burrow#61", "fieldmouseworks/burrow#62"),
        ("fieldmouseworks/burrow#61", "fieldmouseworks/remi#61"),
        ("fieldmouseworks/burrow#61", "fieldmouseworks/burrow#061"),
        // A project thread's link is compared as it is.
        (
            "https://claude.ai/code/project/chan_01Ad?thread=cmsg_01Ad",
            "https://claude.ai/code/project/chan_01ad?thread=cmsg_01ad",
        ),
    ] {
        assert!(!same_task(&some(a), &some(b)), "{a} {b}");
    }
    assert!(!same_task(&some("fieldmouseworks/burrow#61"), &None));
}

#[test]
fn a_new_intent_differing_only_in_its_repositorys_case_is_not_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(Lock::take(dir.path()).unwrap(), key(), None).unwrap();
    let change = observe(&mut store);
    store
        .record(intent(change, "Refs #61", "FieldmouseWorks/burrow#61"))
        .unwrap();
    assert!(matches!(
        store.record(intent(change, "Refs #61", "fieldmouseworks/burrow#61")),
        Err(StoreError::Invalid(Invalid::Duplicate))
    ));
    let task = |s: &Store| {
        s.ledger()
            .change(change)
            .unwrap()
            .intent
            .clone()
            .unwrap()
            .task
    };
    assert_eq!(task(&store).as_deref(), Some("FieldmouseWorks/burrow#61"));
    // A real change of intent still is one.
    store
        .record(intent(change, "Refs #62", "fieldmouseworks/burrow#62"))
        .unwrap();
    store
        .record(intent(
            change,
            "Refs #62, edited",
            "fieldmouseworks/burrow#62",
        ))
        .unwrap();
    assert_eq!(task(&store).as_deref(), Some("fieldmouseworks/burrow#62"));
}

#[test]
fn a_log_already_holding_such_a_pair_still_replays() {
    // The ops written before the rule: an intent, then the same with the
    // repository in another case, appended beneath admission as the old
    // writer did. Replay applies them as written; the rule is admit's only.
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(Lock::take(dir.path()).unwrap(), key(), None).unwrap();
    let change = observe(&mut store);
    let anchor = store.head();
    drop(store);
    let (mut log, _) = OpLog::open(Lock::take(dir.path()).unwrap(), key(), anchor).unwrap();
    for task in ["FieldmouseWorks/burrow#61", "fieldmouseworks/burrow#61"] {
        log.writer()
            .unwrap()
            .0
            .append(intent(change, "Refs #61", task), now())
            .unwrap();
    }
    let anchor = log.head();
    drop(log);
    let store = Store::open(Lock::take(dir.path()).unwrap(), key(), anchor).unwrap();
    let intent = store
        .ledger()
        .change(change)
        .unwrap()
        .intent
        .clone()
        .unwrap();
    assert_eq!(intent.task.as_deref(), Some("fieldmouseworks/burrow#61"));
}
