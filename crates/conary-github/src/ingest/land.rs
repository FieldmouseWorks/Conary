//! Merged PR landing detection and trunk-commit attribution.

use conary_core::ledger::Status;
use conary_core::op::{Authority, Body, Repo};
use conary_core::{ChangeId, CommitId, RevisionId};

use super::{IngestError, Writer, commit, parse_merge_time};
use crate::api::{Commit, Event, PullRequest, Source, User};

/// Who GitHub reports as having merged `pr` at `sha`, from `pr.merged_by` on
/// a single-PR read or from the matching `merged` event in `timeline`.
fn merged_by<'a>(pr: &'a PullRequest, timeline: &'a [Event], sha: &str) -> Option<&'a User> {
    if let Some(user) = pr.merged_by.as_ref() {
        return Some(user);
    }
    timeline
        .iter()
        .rev()
        .find(|e| e.event.as_deref() == Some("merged") && e.commit_id.as_deref() == Some(sha))
        .or_else(|| {
            timeline
                .iter()
                .rev()
                .find(|e| e.event.as_deref() == Some("merged") && e.commit_id.is_none())
        })
        .and_then(|e| e.actor.as_ref())
}

/// A merged PR lands only when its trunk commit is this PR's own merge:
/// a merge commit whose second parent is the PR's head made and signed by
/// GitHub, or a squash/rebase commit linked by GitHub to the PR.
///
/// In steward-gated mode (`own_contexts` holds a non-train status context),
/// the steward must also have settled the head (`settled` is `Some`). In
/// stewardless mode, GitHub's own merge lands with [`Authority::Merge`].
///
/// GitHub shows a PR merged a moment before it links the squash or rebase to
/// it, and only its own merge leaves a PR merged at a commit of one parent
/// that isn't its head (a push that merges it is its head), so until that
/// commit is linked to some PR nothing is recorded: the next read records it.
/// Merged into another branch, it closes without landing on trunk; brought onto
/// trunk by another PR's merge, it closes and that PR records the movement.
/// Anything else that put it on trunk (a direct push, a local unverified
/// merge, a steward bypass, or an undo racing another undo via
/// [`Writer::make_way`]) records [`Body::Outside`] and closes the change.
///
/// Once recorded as [`Body::Outside`], it stays closed unless an explicit
/// reconciliation (`reconcile_outside_since`) covers its earliest `Outside` op.
#[allow(clippy::too_many_arguments)]
pub(super) fn merged(
    w: &mut Writer,
    source: &dyn Source,
    repo: &Repo,
    pr: &PullRequest,
    timeline: &[Event],
    change: ChangeId,
    revision: RevisionId,
    status: Status,
    settled: Option<Authority>,
) -> Result<(), IngestError> {
    if matches!(status, Status::Landed | Status::Reverted) {
        if w.store
            .ledger()
            .change(change)
            .and_then(|c| c.landing.as_ref())
            .is_some_and(|l| l.landed_at.is_none())
            && let Some(at) = pr.merged_at.as_deref()
        {
            w.record(Body::LandedAt {
                change,
                at: parse_merge_time(at)?,
            })?;
        }
        return Ok(());
    }
    let close = |w: &mut Writer| match status {
        Status::Open => w.record(Body::Close { change }),
        _ => Ok(()),
    };
    if !pr.targets_trunk() {
        return close(w);
    }
    let full = repo.to_string();
    let sha = pr
        .merge_commit_sha
        .as_deref()
        .ok_or_else(|| IngestError::Malformed("a merged PR with no merge commit".into()))?;
    let after = commit(sha)?;
    let first_outside = w
        .store
        .ledger()
        .outside()
        .iter()
        .filter(|o| &o.repo == repo && o.after == after)
        .map(|o| o.at)
        .min();
    let reconciling = first_outside.is_some_and(|at| {
        w.config
            .reconcile_outside_since
            .is_some_and(|since| at >= since)
    });
    if first_outside.is_some() && !reconciling {
        return close(w);
    }
    if w.store.ledger().landed_as(repo, &after).is_some() {
        return close(w);
    }
    let landed = source.commit(&full, sha)?;
    let linked = source.commit_pulls(&full, sha)?;
    if sha != pr.head.sha && landed.parents.len() == 1 && linked.is_empty() {
        return Ok(());
    }
    let own = sha != pr.head.sha
        && match landed.parents.as_slice() {
            [_, merged] => merged.sha == pr.head.sha && landed.made_by_github(),
            [_] => linked.contains(&pr.number),
            _ => false,
        };
    if !own && linked.iter().any(|&n| n != pr.number) {
        return close(w);
    }
    let authority = if w.config.steward_gated() {
        settled
    } else {
        let actor = merged_by(pr, timeline, sha);
        Some(Authority::Merge {
            login: actor.map(|u| u.login.clone()),
            id: actor.map(|u| u.id),
        })
    };
    if let (Some(by), true) = (authority, own) {
        let before = trunk_before(source, &full, pr.number, &landed)?;
        let at = pr
            .merged_at
            .as_deref()
            .ok_or_else(|| IngestError::Malformed("a merged PR with no merge time".into()))?;
        let landed_at = parse_merge_time(at)?;
        if w.make_way(change, Some(at))? {
            return w.record(Body::Land {
                change,
                revision,
                before,
                after,
                by,
                landed_at: Some(landed_at),
            });
        }
    }
    if first_outside.is_none() {
        w.record(Body::Outside {
            repo: repo.clone(),
            before: None,
            after,
        })?;
    }
    close(w)
}

/// GitHub merges at most 250 commits; a walk longer than this isn't a landing.
const MAX_LANDED: usize = 300;

/// Trunk just before the commits a landing made, `landed` on top. A merge commit's first
/// parent is. A squash or rebase lays the PR's commits on trunk in a line,
/// each linked to the PR, so trunk before is the first commit back that
/// isn't; counting the PR's own commits would miss the empty ones a rebase
/// drops.
fn trunk_before(
    source: &dyn Source,
    repo: &str,
    number: u64,
    landed: &Commit,
) -> Result<CommitId, IngestError> {
    let mut at = landed.clone();
    for _ in 0..MAX_LANDED {
        let parent = at.parents.first().ok_or_else(|| {
            IngestError::Malformed(format!("trunk commit {} with no parent", at.sha))
        })?;
        if landed.parents.len() > 1 || !source.commit_pulls(repo, &parent.sha)?.contains(&number) {
            return commit(&parent.sha);
        }
        at = source.commit(repo, &parent.sha)?;
    }
    Err(IngestError::Malformed(format!(
        "#{number} landing more than {MAX_LANDED} commits"
    )))
}
