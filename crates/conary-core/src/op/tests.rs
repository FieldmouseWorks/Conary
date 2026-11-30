use super::*;

/// An op recorded before accounts' ids were names its account by login
/// alone: it replays with no id, and reads back as the same bytes, so the
/// hash its line is signed under still holds.
#[test]
fn an_account_recorded_before_ids_replays_unchanged() {
    let actor = r#"{"kind":"bot","login":"renovate[bot]","session":null}"#;
    let read: Actor = serde_json::from_str(actor).unwrap();
    assert_eq!(read.id, None);
    assert_eq!(serde_json::to_string(&read).unwrap(), actor);
    let by = r#"{"kind":"status","login":"steward[bot]"}"#;
    let read: Authority = serde_json::from_str(by).unwrap();
    assert_eq!(
        read,
        Authority::Status {
            login: "steward[bot]".into(),
            id: None,
        }
    );
    assert_eq!(serde_json::to_string(&read).unwrap(), by);
}

/// An account recorded since holds its id beside its login, which a rename
/// leaves alone.
#[test]
fn an_account_is_recorded_with_its_id() {
    let actor = Actor {
        kind: ActorKind::Bot,
        login: "renovate[bot]".into(),
        id: Some(29139614),
        session: None,
    };
    let json = serde_json::to_string(&actor).unwrap();
    assert_eq!(
        json,
        r#"{"kind":"bot","login":"renovate[bot]","id":29139614,"session":null}"#
    );
    assert_eq!(serde_json::from_str::<Actor>(&json).unwrap(), actor);
    let by = Authority::Status {
        login: "steward[bot]".into(),
        id: Some(42),
    };
    let json = serde_json::to_string(&by).unwrap();
    assert_eq!(json, r#"{"kind":"status","login":"steward[bot]","id":42}"#);
    assert_eq!(serde_json::from_str::<Authority>(&json).unwrap(), by);
}
