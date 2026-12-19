//! A repository named in two cases is one repository: what ingest records
//! of a PR doesn't depend on which spelling its caller knew it by.
use super::*;

fn lower() -> Repo {
    REPO.to_lowercase().parse().unwrap()
}

#[test]
fn a_repository_named_in_two_cases_records_one_intent() {
    for (first, second) in [(repo(), lower()), (lower(), repo())] {
        let (_dir, mut store) = open();
        let f = fake();
        let got = pull(&mut store, &f, &f, &config(), &first, 9).unwrap();
        let again = pull(&mut store, &f, &f, &config(), &second, 9).unwrap();
        assert_eq!(again.recorded, 0, "{first} then {second}");
        let c = store.ledger().change(got.change).unwrap();
        let intent = c.intent.as_ref().unwrap();
        assert_eq!(intent.task.as_deref(), Some("fieldmouseworks/burrow#61"));

        // A changed body is a change of intent, whatever the spelling.
        f.edit_pull(REPO, 9, |p| p["body"] = json!("Refs #62"));
        let edited = pull(&mut store, &f, &f, &config(), &first, 9).unwrap();
        assert_eq!(edited.recorded, 1, "{first} then {second}");
        let c = store.ledger().change(got.change).unwrap();
        let intent = c.intent.as_ref().unwrap();
        assert_eq!(
            (intent.body.as_str(), intent.task.as_deref()),
            ("Refs #62", Some("fieldmouseworks/burrow#62"))
        );
        assert_eq!(
            pull(&mut store, &f, &f, &config(), &second, 9)
                .unwrap()
                .recorded,
            0
        );
    }
}

#[test]
fn a_repository_the_body_names_is_kept_as_its_author_wrote_it() {
    let (_dir, mut store) = open();
    let f = fake();
    f.edit_pull(REPO, 9, |p| {
        p["body"] = json!("Closes FieldmouseWorks/remi#37")
    });
    let got = pull(&mut store, &f, &f, &config(), &lower(), 9).unwrap();
    let c = store.ledger().change(got.change).unwrap();
    assert_eq!(
        c.intent.as_ref().unwrap().task.as_deref(),
        Some("FieldmouseWorks/remi#37")
    );
    assert_eq!(
        pull(&mut store, &f, &f, &config(), &repo(), 9)
            .unwrap()
            .recorded,
        0
    );
}
