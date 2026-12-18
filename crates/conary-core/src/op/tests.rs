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

    let merge = Authority::Merge {
        login: Some("TusanHomichi".into()),
        id: Some(41281403),
    };
    let json = serde_json::to_string(&merge).unwrap();
    assert_eq!(
        json,
        r#"{"kind":"merge","login":"TusanHomichi","id":41281403}"#
    );
    assert_eq!(serde_json::from_str::<Authority>(&json).unwrap(), merge);

    let anon = Authority::Merge {
        login: None,
        id: None,
    };
    let json = serde_json::to_string(&anon).unwrap();
    assert_eq!(json, r#"{"kind":"merge"}"#);
    assert_eq!(serde_json::from_str::<Authority>(&json).unwrap(), anon);
}

/// A repository hashes, compares and sorts as its one spelling without making
/// a lowercase copy, and every answer is the one the copies would give.
#[test]
fn a_repo_compares_as_its_lowercase_spelling_without_copying_it() {
    use std::hash::{BuildHasher, RandomState};

    let spellings = [
        "o/r",
        "O/R",
        "a/x",
        "a-b/x",
        "A/x-y",
        "a/xy",
        "ab/x",
        "Fieldmouse/Burrow",
        "zz/a",
        "é/R",
        "É/r",
    ];
    let repos: Vec<Repo> = spellings.iter().map(|s| s.parse().unwrap()).collect();
    let hasher = RandomState::new();
    for a in &repos {
        assert_eq!(a.canonical(), a.to_string().to_ascii_lowercase());
        for b in &repos {
            let key = |r: &Repo| (r.owner.to_ascii_lowercase(), r.name.to_ascii_lowercase());
            assert_eq!(a.cmp(b), key(a).cmp(&key(b)), "{a} against {b}");
            assert_eq!(a == b, key(a) == key(b), "{a} against {b}");
            assert_eq!(
                a.cmp_canonical(b),
                a.canonical().cmp(&b.canonical()),
                "{a} against {b}"
            );
            if a == b {
                assert_eq!(hasher.hash_one(a), hasher.hash_one(b), "{a} against {b}");
            }
        }
    }
    // A name long enough to hash in more than one piece.
    let long = |owner: &str| -> Repo { format!("{owner}/{}", "N".repeat(150)).parse().unwrap() };
    assert_eq!(hasher.hash_one(long("O")), hasher.hash_one(long("o")));
    assert_ne!(hasher.hash_one(long("O")), hasher.hash_one(long("p")));
}
