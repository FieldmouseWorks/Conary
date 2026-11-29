//! When a new intent says nothing its change's current one doesn't.
use crate::op::Repo;

/// Whether two tasks name the same work: equal, or both `owner/name#N` for
/// one issue of one repository whose name they spell in different cases.
/// GitHub ignores case in a repository's name, and a task once took the
/// spelling its writer was given, so the log holds intents that differ in
/// nothing else. Only a new intent is held to this ([`Ledger::admit`](super::Ledger::admit)):
/// [`Ledger::replay`](super::Ledger::replay) applies those already written, as they were written.
/// A project thread's link is compared exactly: its ids are case-sensitive.
pub(super) fn same_task(a: &Option<String>, b: &Option<String>) -> bool {
    fn issue(task: &str) -> Option<(Repo, &str)> {
        let (repo, n) = task.rsplit_once('#')?;
        if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some((repo.parse().ok()?, n))
    }
    match (a, b) {
        (Some(a), Some(b)) => a == b || issue(a).is_some_and(|i| issue(b) == Some(i)),
        (a, b) => a == b,
    }
}

#[cfg(test)]
#[path = "intent/tests.rs"]
mod tests;
