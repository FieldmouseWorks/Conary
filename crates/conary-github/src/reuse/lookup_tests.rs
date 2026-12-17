//! Gate reuse under its configuration file: one that doesn't read trusts
//! nothing. What it answers once it reads is in the parent `reuse` tests.

use conary_core::ledger::Ledger;

use super::*;

/// A configuration that isn't there, or doesn't read, leaves every ask
/// `unknown`: nothing is trusted and GitHub isn't asked.
#[test]
fn a_configuration_that_doesnt_read_is_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let asked = Asked {
        repo: "Acme/app".parse().unwrap(),
        commit: "00000000000000000000000000000000000000c1".into(),
        tree: "7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e".into(),
        checks: ["crates".to_owned(), "vm-tests".to_owned()].into(),
    };
    let missing = dir.path().join("gate-reuse.json");
    let is_unknown = |a: &Answer| matches!(a, Answer::Unknown { .. });
    let a = covers_as_configured(&missing, Ok(&Ledger::default()), &asked);
    assert!(is_unknown(&a), "{a:?}");
    std::fs::write(
        &missing,
        r#"{"listen": "127.0.0.1:1", "repos": ["Acme/app"]}"#,
    )
    .unwrap();
    let a = covers_as_configured(&missing, Ok(&Ledger::default()), &asked);
    assert!(is_unknown(&a), "{a:?}");
}
