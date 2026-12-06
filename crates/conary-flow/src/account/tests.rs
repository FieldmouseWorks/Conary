use super::*;

fn user(login: &str, id: u64) -> User {
    User {
        login: login.into(),
        id,
        kind: "Bot".into(),
    }
}

fn steward() -> Account {
    Account {
        login: "steward[bot]".into(),
        id: NonZeroU64::new(42).unwrap(),
    }
}

#[test]
fn an_account_is_its_id_whatever_its_login() {
    let accounts = Accounts::from([steward()]);
    assert!(accounts.holds(&user("steward[bot]", 42)));
    // Renamed: the same account.
    assert!(accounts.holds(&user("renamed-steward[bot]", 42)));
    // Its old login, taken by another account: a stranger.
    assert!(!accounts.holds(&user("steward[bot]", 99)));
    assert!(!accounts.has(None));
    assert!(!Accounts::default().holds(&user("steward[bot]", 42)));
}

#[test]
fn configuration_never_takes_a_login_without_its_id() {
    for input in [
        r#""steward[bot]""#,
        r#"{"login":"steward[bot]"}"#,
        r#"{"login":"steward[bot]","id":"42"}"#,
        r#"{"login":"steward[bot]","id":0}"#,
        r#"{"login":"steward[bot]","id":42,"type":"Bot"}"#,
    ] {
        assert!(serde_json::from_str::<Account>(input).is_err(), "{input}");
    }
    assert!(serde_json::from_str::<Accounts>(r#"["steward[bot]"]"#).is_err());
    let read: Accounts = serde_json::from_str(r#"[{"login":"steward[bot]","id":42}]"#).unwrap();
    assert_eq!(read, Accounts::from([steward()]));
}

#[test]
fn an_environment_list_of_accounts_may_be_empty_but_never_a_bare_login() {
    assert_eq!("".parse::<Accounts>(), Ok(Accounts::default()));
    assert_eq!(
        "steward[bot]:42,".parse::<Accounts>(),
        Ok(Accounts::from([steward()]))
    );
    let two: Accounts = "steward[bot]:42, other[bot]:7".parse().unwrap();
    assert_eq!(two.iter().count(), 2);
    assert!("steward[bot]:42,steward[bot]".parse::<Accounts>().is_err());
}

#[test]
fn the_command_line_spells_an_account_login_colon_id() {
    assert_eq!("steward[bot]:42".parse::<Account>(), Ok(steward()));
    assert_eq!(steward().to_string().parse::<Account>(), Ok(steward()));
    for bad in [
        "steward[bot]",
        "steward[bot]:",
        ":42",
        "steward[bot]:0",
        "a:b:42",
        "s:x",
    ] {
        assert!(bad.parse::<Account>().is_err(), "{bad}");
    }
}
