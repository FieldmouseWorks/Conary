//! Leaving, reseating, dropping candidates, and writing the train's status
//! without repeating an unchanged state (Conary#689).

use super::*;

/// What putting the train's status (`CONTEXT`) on a head did.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Marked {
    /// GitHub shows it: written now, or already the newest of the train's.
    Shown,
    /// GitHub refused it for good, the head's `CONTEXT` at its 1,000-status
    /// cap (HTTP 422): what the head said before still stands. No write on
    /// that head will ever take, so the op it was for goes ahead without it
    /// rather than failing every step (Conary#689); a landing is the one
    /// thing that can't.
    Capped,
}

/// Puts the train's status on `sha`, a cap GitHub refuses it for being
/// [`Marked::Capped`].
fn put_mark(
    forge: &dyn Forge,
    repo: &str,
    sha: &str,
    mark: Mark,
    description: &str,
    url: Option<&str>,
) -> Result<Marked, TrainError> {
    match forge.mark(repo, sha, mark, description, url) {
        Ok(()) => Ok(Marked::Shown),
        Err(e) if e.status_cap() => Ok(Marked::Capped),
        Err(e) => Err(e.into()),
    }
}

/// Puts the train's status (`CONTEXT`) on `sha` ([`put_mark`]) unless the
/// head's newest status of `CONTEXT` by one of `config.reviewers` already
/// has the same state. For `Mark::Landing`, the description must also match
/// (since `landing_marked` checks the candidate id in the description for
/// crash recovery).
#[allow(clippy::too_many_arguments)]
pub(super) fn mark_if_changed(
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    repo: &str,
    sha: &str,
    mark: Mark,
    description: &str,
    url: Option<&str>,
) -> Result<Marked, TrainError> {
    let state = match mark {
        Mark::Landing => "success",
        Mark::Waiting => "pending",
        Mark::Red => "failure",
        Mark::Refused => "error",
    };
    let statuses = source.statuses(repo, sha)?;
    let matches = statuses
        .iter()
        .find(|s| s.context == CONTEXT)
        .is_some_and(|s| {
            s.state == state
                && s.creator
                    .as_ref()
                    .is_some_and(|u| config.reviewers.iter().any(|r| r == &u.login))
                && (mark != Mark::Landing || s.description.as_deref() == Some(description))
        });
    if matches {
        return Ok(Marked::Shown);
    }
    put_mark(forge, repo, sha, mark, description, url)
}

/// What leaving did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leaving {
    Left,
    /// Left the train, though GitHub permanently refused `conary/train` with
    /// HTTP 422 (1,000-status cap) so the caller should record the cap and
    /// stop retrying status writes on this head.
    LeftCapped,
    /// It wasn't in the train.
    NotIn,
    /// It's in the candidate in flight, whose landing of this PR has
    /// started and isn't settled: it stays until a step settles that.
    Landing(u64),
}

impl Leaving {
    /// Whether the PR left the train.
    pub fn left(self) -> bool {
        matches!(self, Self::Left | Self::LeftCapped)
    }
}

/// [`leave_checked`], under the ledger's lock.
#[allow(clippy::too_many_arguments)]
pub(super) fn held_leave_with(
    store: &mut Store,
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    pr: u64,
    why: Left,
    is_capped: &mut dyn FnMut(u64, &str) -> bool,
) -> Result<Leaving, TrainError> {
    let said = if why == Left::Below {
        land::BELOW
    } else {
        "out of the train"
    };
    out(store, forge, source, config, repo, pr, why, said, is_capped)
}

/// [`leave`], its head's train status saying `said`.
#[allow(clippy::too_many_arguments)]
pub(super) fn out(
    store: &mut Store,
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    pr: u64,
    why: Left,
    said: &str,
    is_capped: &mut dyn FnMut(u64, &str) -> bool,
) -> Result<Leaving, TrainError> {
    let change = change_of(store, repo, pr)?;
    let body = Body::Leave {
        change,
        why,
        trunk: None,
    };
    match store.ledger().check(&body) {
        Ok(()) => {}
        Err(Invalid::NotInTrain) => return Ok(Leaving::NotIn),
        Err(e) => return Err(StoreError::Invalid(e).into()),
    }
    // In flight, every change the candidate has left to land stays in, as
    // its leaving would stop the candidate; stopped, the one landing.
    if let Some((c, landing)) = open_landing_checked(store, source, repo, is_capped)?
        && let left = if c.state == State::Green {
            &c.changes[c.landed.len()..]
        } else {
            &c.changes[c.landed.len()..=c.landed.len()]
        }
        && left.iter().any(|m| m.change == change)
    {
        return Ok(Leaving::Landing(landing));
    }
    let member = store
        .ledger()
        .train(repo)
        .and_then(|t| t.joined().iter().find(|m| m.change == change))
        .expect("check: it's in it")
        .clone();
    let head = head_of(store, &member);
    // A capped status doesn't trap a PR in the train, stalling the PRs
    // behind it (Conary#689).
    let capped = is_capped(pr, head.as_str())
        || mark_if_changed(
            forge,
            source,
            config,
            &repo.to_string(),
            head.as_str(),
            Mark::Waiting,
            said,
            None,
        )? == Marked::Capped;
    store.reading()?;
    match store.record(body) {
        Ok(_) => Ok(if capped {
            Leaving::LeftCapped
        } else {
            Leaving::Left
        }),
        Err(StoreError::Invalid(Invalid::NotInTrain)) => Ok(Leaving::NotIn),
        Err(e) => Err(e.into()),
    }
}

/// Takes each change in the repo's train raised by a label since it joined
/// out ([`conary_core::Ledger::raised_since_join`], [`Left::Unready`]): the
/// steward settled it without the label, so it's settled again with it
/// before it joins again. Then puts each change below its class (an R2
/// revision that isn't alone: [`conary_core::Ledger::below_class`]) back in
/// alone, at the back ([`Left::Below`]). Either takes it out of a gating
/// candidate, which then waits again without it. One a green candidate has
/// left to land stays for now: [`land_next`] does either instead of landing
/// it, once the merges ahead of it are settled. The PRs it took out, and
/// the PRs it reseated.
pub(super) fn reseat(
    store: &mut Store,
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    is_capped: &mut dyn FnMut(u64, &str) -> bool,
) -> Result<(Vec<u64>, Vec<u64>), TrainError> {
    store.refresh()?;
    let mut unready = Vec::new();
    for m in store.ledger().raised_since_join(repo) {
        let pr = pr_of(store, m.change);
        if out(
            store,
            forge,
            source,
            config,
            repo,
            pr,
            Left::Unready,
            land::RAISED,
            is_capped,
        )?
        .left()
        {
            unready.push(pr);
        }
    }
    let mut reseated = Vec::new();
    for m in store.ledger().below_class(repo) {
        let pr = pr_of(store, m.change);
        if held_leave_with(
            store,
            forge,
            source,
            config,
            repo,
            pr,
            Left::Below,
            is_capped,
        )?
        .left()
        {
            reseated.push(pr);
        }
    }
    Ok((unready, reseated))
}

/// [`drop_candidate`], under the ledger's lock.
pub(super) fn held_drop_candidate(
    store: &mut Store,
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    candidate: CandidateId,
    check: &mut dyn FnMut() -> Result<(), String>,
) -> Result<(), TrainError> {
    let Some(c) = store
        .ledger()
        .candidate(candidate)
        .filter(|c| &c.repo == repo)
        .cloned()
    else {
        return Err(TrainError::NotHere(candidate));
    };
    store
        .ledger()
        .check(&Body::Verdict {
            candidate,
            verdict: Verdict::Dropped,
        })
        .map_err(StoreError::Invalid)?;
    if let Some((open, pr)) = open_landing(store, source, repo)?
        && open.id == candidate
    {
        return Err(TrainError::Landing(pr));
    }
    check().map_err(TrainError::Refused)?;
    dropped(store, forge, source, config, &c, "dropped")
}

/// Records a candidate dropped. A green one (alone, or green on passes
/// nobody attested) may have its next head saying it's landing, from a step
/// stopped before its merge: that goes to pending first, since the
/// candidate isn't landing it any more.
pub(super) fn dropped(
    store: &mut Store,
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    c: &Candidate,
    why: &str,
) -> Result<(), TrainError> {
    if c.state == State::Green {
        let next = &c.changes[c.landed.len()];
        let description = format!("candidate {} {why}, waiting in the train again", c.id);
        // Capped, its head may still say it's landing: its own landing
        // mark is capped too, so it never lands on that head.
        let _ = mark_if_changed(
            forge,
            source,
            config,
            &c.repo.to_string(),
            head_of(store, next).as_str(),
            Mark::Waiting,
            &description,
            None,
        )?;
    }
    store.record(Body::Verdict {
        candidate: c.id,
        verdict: Verdict::Dropped,
    })?;
    Ok(())
}
