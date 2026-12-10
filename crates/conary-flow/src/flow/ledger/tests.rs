//! Reconciling a PR's intents reads GitHub once for all of them.

use super::*;
use crate::api::Source;
use crate::sim::{Call, Hub, REMI};

const TRUNK: &str = "1111111111111111111111111111111111111111";

fn head(n: u64) -> String {
    format!("{n:0>40}")
}

fn intent(head: &str) -> Landing {
    Landing {
        permission: None,
        head: head.into(),
        target: String::new(),
        revision: None,
        base: TRUNK.into(),
        accepted: false,
        retry: false,
    }
}

/// PR #3 open at head 3, two intents for it (head 2's, superseded, and
/// head 3's) based on trunk, and three commits on trunk since.
fn case() -> (Hub, crate::api::PullRequest, Vec<String>) {
    let hub = Hub::new(REMI, TRUNK);
    hub.pr(REMI, 3, &head(3));
    let mut at = TRUNK.to_owned();
    let trunk: Vec<String> = ["a", "b", "c"]
        .iter()
        .map(|patch| {
            at = hub.add(&at, patch);
            at.clone()
        })
        .collect();
    hub.set_branch(REMI, "main", &at);
    let pull = hub.pull(REMI, 3).unwrap();
    (hub, pull, trunk)
}

fn told(hub: &Hub, pull: &crate::api::PullRequest) -> Vec<bool> {
    let mut intents = [intent(&head(2)), intent(&head(3))];
    let repo = REMI.parse().unwrap();
    retry(hub, &repo, 3, pull, intents.iter_mut()).unwrap();
    intents.iter().map(|i| i.retry).collect()
}

/// Two intents for one target and base: its tip, the comparison and each
/// commit's PRs are asked once, and each intent is told as alone.
#[test]
fn intents_sharing_a_target_ask_github_once() {
    let (hub, pull, trunk) = case();
    assert_eq!(told(&hub, &pull), [true, true]);
    assert_eq!(hub.count(Call::Branch), 1);
    assert_eq!(hub.count(Call::CompareCommits), 1);
    assert_eq!(hub.count(Call::CommitPulls), trunk.len());

    // The PR linked to trunk's second commit: neither may go again, and
    // trunk's last commit is asked about by neither.
    let (hub, pull, trunk) = case();
    hub.link(REMI, &trunk[1], &[3]);
    assert_eq!(told(&hub, &pull), [false, false]);
    assert_eq!(hub.count(Call::CommitPulls), 2);
}

/// An intent accepted already is left as it is, and costs no read.
#[test]
fn an_accepted_intent_asks_nothing() {
    let (hub, pull, _) = case();
    let mut accepted = intent(&head(3));
    accepted.accepted = true;
    let repo = REMI.parse().unwrap();
    retry(&hub, &repo, 3, &pull, std::iter::once(&mut accepted)).unwrap();
    assert!(!accepted.retry);
    for call in [Call::Branch, Call::CompareCommits, Call::CommitPulls] {
        assert_eq!(hub.count(call), 0, "{call:?}");
    }
}
