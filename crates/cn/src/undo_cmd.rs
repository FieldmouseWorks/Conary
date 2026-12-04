//! What `cn undo` says it did: the undos it opened or found, one it
//! opened and couldn't record, what trunk already lacks, and the repos
//! whose notes it writes after.

use serde_json::json;

use conary_core::op::Repo;
use conary_core::{ChangeId, Ledger};
use conary_github::undo::{How, Undid, Undone, Unrecorded};

use crate::Cli;

pub(crate) fn print_undone(cli: &Cli, got: &Undone, ledger: &Ledger) {
    let u = ledger.change(got.change).expect("undo recorded it");
    let reverts: Vec<String> = got.reverts.iter().map(|id| id.to_string()).collect();
    if cli.human {
        let how = match got.how {
            How::Opened { conflicts: false } => "opened",
            How::Opened { conflicts: true } => {
                "opened, conflicting with trunk: what came after builds on it"
            }
            How::Found => "open already",
        };
        println!("{}: reverts {}, {how}", u.url(), reverts.join(", "));
        if !got.left.is_empty() {
            let left: Vec<String> = got.left.iter().map(|id| id.to_string()).collect();
            println!(
                "  left out, conflicting with the others: {}",
                left.join(", ")
            );
        }
        return;
    }
    let (opened, conflicts) = match got.how {
        How::Opened { conflicts } => (true, Some(conflicts)),
        How::Found => (false, None),
    };
    println!(
        "{}",
        json!({"change": u.id.to_string(), "pr": u.pr, "url": u.url(), "reverts": reverts,
               "left": got.left.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
               "opened": opened, "conflicts": conflicts, "recorded": got.recorded})
    );
}

/// The repos an undo writes the notes of: those of what it found or
/// opened, and of what was asked, that the ledger keeps. One it keeps
/// nothing of has no notes, and isn't asked about.
pub(crate) fn noted(
    ledger: &Ledger,
    done: &Undid,
    change: Option<ChangeId>,
    repo: Option<&Repo>,
) -> Vec<Repo> {
    let mut repos: Vec<Repo> = done
        .undos
        .iter()
        .map(|u| u.change)
        .chain(change)
        .filter_map(|id| ledger.change(id).map(|c| c.repo.clone()))
        .chain(repo.cloned())
        .filter(|r| ledger.changes().any(|c| &c.repo == r))
        .collect();
    repos.sort();
    repos.dedup();
    repos
}

pub(crate) fn print_unrecorded(cli: &Cli, u: &Unrecorded) {
    if cli.human {
        println!(
            "{}: opened, and stopped before it was recorded: run it again to record it",
            u.url()
        );
    } else {
        println!("{}", json!({"unrecorded": u.url(), "pr": u.pr}));
    }
}

pub(crate) fn print_gone(cli: &Cli, gone: &[ChangeId]) {
    if gone.is_empty() {
        return;
    }
    let gone: Vec<String> = gone.iter().map(ChangeId::to_string).collect();
    if cli.human {
        println!(
            "trunk already lacks what these brought: {}",
            gone.join(", ")
        );
    } else {
        println!("{}", json!({"gone": gone}));
    }
}
