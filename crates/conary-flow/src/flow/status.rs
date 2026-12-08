//! Writing `review-settled` without repeating an unchanged state, and
//! handling GitHub's permanent 422 cap of 1,000 statuses per commit/context.

use crate::account::Accounts;

use super::persist::Result;
use super::*;

/// Decision description when a PR's head has reached GitHub's 1,000-status cap
/// and cannot take the status needed to proceed.
pub(crate) const CAP_WAIT: &str =
    "Commit hit GitHub's 1,000-status cap; push a new commit to continue";

/// What an attempt to write `review-settled` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Wrote a new status to GitHub.
    Written,
    /// GitHub's newest `review-settled` status by a flow author already had
    /// the target state, so no write was sent.
    Skipped,
    /// GitHub permanently refused the status for this head (HTTP 422 cap),
    /// recorded on the PR so future passes do not retry it.
    Capped,
}

fn cap_marker(head: &str) -> String {
    format!("<!-- conary-status-cap:{head} -->")
}

fn cap_comment(head: &str, context: &str) -> String {
    let short: String = head.chars().take(12).collect();
    format!(
        "Commit `{short}` reached GitHub's 1,000-status cap for `{context}`, so Conary can no longer update its status on this head. Push a new commit to continue.\n\n{}",
        cap_marker(head)
    )
}

/// Whether `record`'s recorded status cap prevents granting landing or train
/// permission on `f.revision.head`.
pub(crate) fn blocked_by_cap(record: &Record, f: &Facts, next: &Next) -> bool {
    let head = &f.revision.head;
    if record.is_settlement_capped(head) {
        return true;
    }
    (matches!(next.step, Step::JoinTrain) || f.train.seat.is_some())
        && record.is_capped(head, crate::train::CONTEXT)
}

/// Whether `step` is a vacating/cleanup action that must still run even
/// when `review-settled` has hit GitHub's permanent 1,000-status cap.
pub(crate) fn cap_allows_cleanup(step: &Step) -> bool {
    matches!(
        step,
        Step::DisableAutoMerge
            | Step::CloseAlreadyLanded
            | Step::StopJob(_)
            | Step::CancelDeferred(_)
    )
}

/// Records that `(head, context)` hit GitHub's permanent 422 status cap,
/// removes any matching grant `(head, context)` from local live/cleanup sets,
/// and ensures the PR has its one comment for `head`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_cap<G: Write>(
    github: &G,
    repo: &str,
    pr: u64,
    head: &str,
    context: &str,
    authors: &Accounts,
    data: &Data,
    record: &mut Record,
) -> Result<()> {
    let entry = record.capped.entry(head.to_owned()).or_default();
    let mut dirty = entry.contexts.insert(context.to_owned());
    let grant = Grant::new(head, context);
    dirty |= record.cleanup.remove(&grant);
    dirty |= record.live.remove(&grant);
    if dirty {
        data.save(pr, record)?;
    }
    notify_capped(github, repo, pr, head, context, authors, data, record)
}

/// Posts at most one comment per capped head on `pr`, explaining that the head
/// reached GitHub's 1,000-status cap and needs a new commit.
#[allow(clippy::too_many_arguments)]
pub(crate) fn notify_capped<G: Write>(
    github: &G,
    repo: &str,
    pr: u64,
    head: &str,
    context: &str,
    authors: &Accounts,
    data: &Data,
    record: &mut Record,
) -> Result<()> {
    if record.capped.get(head).is_none_or(|c| c.commented) {
        return Ok(());
    }
    let marker = cap_marker(head);
    let already = github.comments(repo, pr)?.iter().any(|c| {
        authors.has(c.user.as_ref()) && c.body.as_deref().is_some_and(|b| b.contains(&marker))
    });
    if !already {
        github.comment(repo, pr, &cap_comment(head, context))?;
    }
    if let Some(entry) = record.capped.get_mut(head) {
        entry.commented = true;
    }
    data.save(pr, record)?;
    Ok(())
}

/// Writes `context` on `head` unless:
/// - `(head, context)` already hit GitHub's permanent 422 cap (in which case
///   no status write is retried and the one cap comment is ensured), or
/// - `head`'s newest `context` status by one of `authors` already has
///   the target state (`success` when `settled`, `pending` otherwise).
#[allow(clippy::too_many_arguments)]
pub(crate) fn write<G: Write>(
    github: &G,
    repo: &str,
    pr: u64,
    head: &str,
    context: &str,
    settled: bool,
    stage: Option<Stage>,
    text: &str,
    authors: &Accounts,
    data: &Data,
    record: &mut Record,
) -> Result<Outcome> {
    if record.is_capped(head, context) {
        notify_capped(github, repo, pr, head, context, authors, data, record)?;
        return Ok(Outcome::Capped);
    }
    let state = if settled { "success" } else { "pending" };
    let statuses = github.statuses(repo, head)?;
    if crate::api::status_state_matches(&statuses, context, state, authors) {
        if record.note_settled_context(head, context) {
            data.save(pr, record)?;
        }
        let _ = data.record_status(pr, head, settled, stage, text, super::jobs::now());
        return Ok(Outcome::Skipped);
    }
    match github.status(repo, head, context, settled, text) {
        Ok(()) => {
            if record.note_settled_context(head, context) {
                data.save(pr, record)?;
            }
            let _ = data.record_status(pr, head, settled, stage, text, super::jobs::now());
            Ok(Outcome::Written)
        }
        Err(e) if e.status_cap() => {
            record_cap(github, repo, pr, head, context, authors, data, record)?;
            Ok(Outcome::Capped)
        }
        Err(e) => Err(Box::new(e)),
    }
}
