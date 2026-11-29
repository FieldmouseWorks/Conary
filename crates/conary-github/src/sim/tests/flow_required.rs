//! A check the machine requires attested (`evidence.require`) takes its
//! state only from a run that may attest it (Conary#692): a GitHub Actions
//! job, or one a trusted producer signed. A status of its name, or another
//! App's unsigned run, says nothing of it: no pass, no failure, no run.
//! Every other context reads as it did.
use super::flow_pass_case::{Case, REPO};
use super::head;
use crate::api::Source;
use crate::flow::*;
use serde_json::json;

fn landed(c: &Case) -> bool {
    c.hub.pull(REPO, 3).unwrap().is_merged()
}

/// The decision of a dry pass.
fn next(c: &Case) -> Next {
    let reports = c.pass(jobs::now(), true);
    assert_eq!(reports[0].error, None);
    reports[0].next.clone().unwrap()
}

/// Waiting on CI for the required `check`, with nothing landed.
fn waits_on_check(c: &Case, why: &str) {
    let n = next(c);
    assert_eq!(
        (n.stage, n.step),
        (Stage::Ci, Step::Wait { until: None }),
        "{why}: {}",
        n.description
    );
    assert!(n.description.contains("check"), "{why}: {}", n.description);
    assert!(!landed(c), "{why}");
}

/// Another App's unsigned run of `name` on the head: `conclusion`, or
/// still going.
fn stand_in(c: &Case, name: &str, conclusion: Option<&str>) {
    let id = c.hub.run_id();
    let status = if conclusion.is_some() {
        "completed"
    } else {
        "in_progress"
    };
    c.hub.add_check(
        &head(3),
        json!({"id": id, "name": name, "status": status, "conclusion": conclusion,
               "app": {"slug": "another-app"}}),
    );
}

#[test]
fn a_status_under_a_required_name_says_nothing_of_it() {
    for state in ["success", "failure", "error", "pending"] {
        // Alone, the check has no word: it's pending, and the PR waits on
        // CI rather than on the landing gate's refusal every pass.
        let c = Case::new();
        c.clean_review();
        c.hub.remove_check(&head(3), "check");
        c.hub
            .post_status(&head(3), json!({"context": "check", "state": state}));
        waits_on_check(&c, state);
        // Beside the check's attested run, in any spelling, it changes
        // nothing: the PR lands.
        let c = Case::new();
        c.clean_review();
        c.hub
            .post_status(&head(3), json!({"context": "Check", "state": state}));
        let reports = c.pass(jobs::now(), false);
        assert_eq!(reports[0].error, None, "{state}");
        assert!(landed(&c), "{state}: {:?}", reports[0].next);
    }
    // A status of a context that isn't required is CI, as it was.
    let c = Case::new();
    c.clean_review();
    c.hub
        .post_status(&head(3), json!({"context": "lint", "state": "failure"}));
    c.pass(jobs::now(), false);
    assert!(!landed(&c), "a failed ordinary status");
}

#[test]
fn another_apps_run_of_a_required_name_says_nothing_of_it() {
    // Beside the check's attested Actions run, whatever it says or while it
    // runs: the PR lands.
    for conclusion in [Some("failure"), Some("success"), None] {
        let c = Case::new();
        c.clean_review();
        stand_in(&c, "check", conclusion);
        let reports = c.pass(jobs::now(), false);
        assert_eq!(reports[0].error, None, "{conclusion:?}");
        assert!(landed(&c), "{conclusion:?}: {:?}", reports[0].next);
    }
    // Alone, its pass is no pass: the PR waits on CI for the check.
    let c = Case::new();
    c.clean_review();
    c.hub.remove_check(&head(3), "check");
    stand_in(&c, "check", Some("success"));
    waits_on_check(&c, "a stand-in's pass alone");
}

#[test]
fn a_required_check_a_trusted_producer_signed_counts() {
    // Not an Actions job, but a service the machine trusts for the check
    // signed its pass on this head: that's the check's word, and it lands.
    let mut c = Case::new();
    c.clean_review();
    c.hub.remove_check(&head(3), "check");
    c.produce(&head(3), "check", Some("success"));
    let reports = c.pass(jobs::now(), false);
    assert_eq!(reports[0].error, None);
    assert!(landed(&c), "{:?}", reports[0].next);
}
