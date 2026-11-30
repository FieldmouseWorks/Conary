//! Landing a green candidate: each of its changes through its own PR's
//! merge, in order, with nothing merged twice, nothing merged that the
//! candidate no longer stands behind, and no head's train status a success
//! once its landing is over.

use super::*;
use crate::api::PullRequest;
use conary_core::ledger::Status;

/// The train's status on a head it took out because the steward no longer
/// says it's settled.
pub(super) const UNSETTLED: &str = "out of the train: the steward no longer says it's settled";

/// The train's status on a head it took out because a label raises it that
/// it didn't join with.
pub(super) const RAISED: &str = "out of the train: labelled to raise its class since it joined";

/// The train's status on a head it put back in alone, classed R2 since it
/// joined.
pub(super) const BELOW: &str = "back in the train alone, classed R2 since it joined";

/// What a step's owner says of the PRs it lands: the ones it decided out of
/// the train ([`decided_out`]), its look again right before each PR is
/// marked landing and merged (after the last ledger write ahead of the
/// merge), whose `false` stops the step without marking or merging it, and
/// whether a `(pr, head)` has already hit GitHub's permanent 422 status cap for
/// the train's status so guaranteed-failing cleanup writes are not retried.
pub(crate) struct Look<'a> {
    pub(crate) out: &'a [u64],
    pub(crate) before_land: &'a mut dyn FnMut(&mut Store, u64) -> Result<bool, TrainError>,
    pub(crate) is_capped: &'a mut dyn FnMut(u64, &str) -> bool,
}

/// Takes out of the train each PR its owner decided `out`, as it would have
/// itself had GitHub taken all it wrote of that, before anything is built
/// or gated: no gate runs for a PR that won't land. One a green candidate in
/// flight has left to land stays for [`land_next`], so the landings ahead of
/// it aren't undone, and one in an open landing stays as [`super::leave`]
/// keeps it. The PRs it took out.
pub(super) fn decided_out(
    store: &mut Store,
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    look: &mut Look<'_>,
) -> Result<Vec<u64>, TrainError> {
    let mut left = Vec::new();
    for &pr in look.out {
        let ledger = store.ledger();
        let landing = ledger
            .train(repo)
            .and_then(|t| t.in_flight())
            .and_then(|id| ledger.candidate(id))
            .filter(|c| c.state == State::Green)
            .is_some_and(|c| {
                c.changes[c.landed.len()..]
                    .iter()
                    .any(|m| ledger.change(m.change).is_some_and(|c| c.pr == pr))
            });
        if !landing
            && held_leave_with(
                store,
                forge,
                source,
                config,
                repo,
                pr,
                Left::Unready,
                look.is_capped,
            )?
            .left()
        {
            left.push(pr);
        }
    }
    Ok(left)
}

/// Lands a green candidate's next change, through its PR's merge at the head
/// the candidate holds. The PR is read first, so a merge made since the last
/// step is recorded rather than tried again, and so is one GitHub took but
/// doesn't show yet ([`merge_unshown`]): the step waits for it. A candidate
/// alone lands only while trunk is still its base: once trunk has moved
/// it's dropped, to be built again on trunk as it is. A PR that targets
/// another branch than trunk now is refused, since its merge would land
/// there, read again just before the merge. Then the train's status goes on its head, which the repo's rules
/// can require, and GitHub merges it or refuses. A refused PR's status says
/// so before the ledger takes it out, so a step stopped in between comes
/// back to it. A candidate green on passes nobody attested
/// ([`Candidate::green_unattested`]) merges nothing more: once a merge it
/// made is recorded, it's dropped, and what's left of it is built again.
/// The last landing's head is retired first ([`retired`]). `Some` when the
/// train waits on GitHub showing the merge.
#[allow(clippy::too_many_arguments)]
pub(super) fn land_next(
    store: &mut Store,
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    trunk: &str,
    c: &Candidate,
    stepped: &mut Stepped,
    look: &mut Look<'_>,
) -> Result<Option<Now>, TrainError> {
    let repo = &c.repo;
    retired(store, forge, source, config, c, stepped, look)?;
    let next = &c.changes[c.landed.len()];
    let pr = pr_of(store, next.change);
    let head = head_of(store, next);
    let moved = |store: &Store| {
        store
            .ledger()
            .candidate(c.id)
            .is_none_or(|now| now.state != State::Green || now.landed.len() > c.landed.len())
    };
    store.reading()?;
    let (got, pull) = ingest::pulled(store, source, config, repo, pr)?;
    if moved(store) {
        return Ok(None);
    }
    // Merged, though ingest can't place the merge yet: GitHub links a squash
    // or rebase to its PR a moment after it shows the PR merged. It's waited
    // for, never merged again.
    if pull.is_merged() {
        return Ok(Some(landing(store, c)));
    }
    let full = repo.to_string();
    let at = forge
        .branch(&full, trunk)?
        .ok_or_else(|| TrainError::NoTrunk(trunk.to_owned()))?;
    if merge_unshown(source, &full, pr, head.as_str(), c, &at)? {
        return Ok(Some(landing(store, c)));
    }
    // Its owner decided it out, whatever GitHub took of what it wrote for
    // that: it leaves here, once a merge GitHub took is settled above and
    // before anything below drops, reseats or reads for it, as one the
    // steward no longer says is settled does.
    if look.out.contains(&pr) {
        unsettled(
            store,
            forge,
            source,
            config,
            &full,
            &head,
            next.change,
            pr,
            stepped,
        )?;
        return Ok(None);
    }
    let drop = if c.green_unattested() {
        Some("was green on passes nobody attested")
    } else if c.alone && at != c.base.as_str() {
        Some("was built on a trunk that has moved")
    } else {
        None
    };
    if let Some(why) = drop {
        dropped(store, forge, source, config, c, why)?;
        stepped.verdicts.push((c.id, Verdict::Dropped));
        return Ok(None);
    }
    // The steward's word on its head, read with it just now: one it no
    // longer says is settled (a hold, a finding, a draft) leaves instead,
    // whatever the branch's rules, as its merge would be no landing of the
    // steward's but an outside op (DESIGN 4.5).
    if !got.settled {
        unsettled(
            store,
            forge,
            source,
            config,
            &full,
            &head,
            next.change,
            pr,
            stepped,
        )?;
        return Ok(None);
    }
    // Classed R2 since it joined: its landing here would be on a tree no
    // gate ran, with changes after it in the candidate. It goes back in
    // alone instead, and the rest wait again.
    if reseat_if_below(
        store,
        forge,
        source,
        config,
        repo,
        &full,
        next.change,
        pr,
        &head,
        stepped,
    )? {
        return Ok(None);
    }
    let elsewhere = if c.trunk != trunk {
        Some(format!(
            "candidate {} was built on {}, not {trunk}",
            c.id, c.trunk
        ))
    } else if pull.base.name != trunk {
        Some(format!("it targets {}, not {trunk}", pull.base.name))
    } else {
        None
    };
    // One that may land here: the commits its merge squashes, read before
    // the mark goes up, as their trailers go in the landing commit's
    // message, which the merge's head pins. One whose trailers can't all be
    // read isn't landed without them.
    let messages = match elsewhere {
        Some(why) => Err(why),
        None => messages(&source.compare_commits(&full, &at, head.as_str())?),
    };
    let (why, description) = match messages {
        Err(why) => (why.clone(), why),
        Ok(messages) => {
            // Re-read the ledger before `before_land` (and re-check after it,
            // with no further lock wait) so an R2 class upgrade recorded
            // meanwhile reseats the PR instead of landing it in a mixed batch.
            store.refresh()?;
            if reseat_if_below(
                store,
                forge,
                source,
                config,
                repo,
                &full,
                next.change,
                pr,
                &head,
                stepped,
            )? {
                return Ok(None);
            }
            if !(look.before_land)(store, pr)? {
                return Ok(Some(landing(store, c)));
            }
            if reseat_if_below(
                store,
                forge,
                source,
                config,
                repo,
                &full,
                next.change,
                pr,
                &head,
                stepped,
            )? {
                return Ok(None);
            }
            // Reuse an exact flow-authored `Mark::Landing` for `c.id` already
            // newest on GitHub so retries after transient merge failures don't
            // burn status slots or hit the 422 cap; any stale or outsider
            // `"success"` still gets overwritten (`mark_if_changed`). One
            // GitHub won't take is no landing: the head can't say it's
            // landing, so it's refused out rather than merged unmarked, and
            // the step goes on without it.
            if mark_if_changed(
                forge,
                source,
                config,
                &full,
                head.as_str(),
                Mark::Landing,
                &landing_with(c.id),
                None,
            )? == Marked::Capped
            {
                capped(stepped, pr, &head);
                (CAPPED.to_owned(), CAPPED.to_owned())
            } else {
                // Read again with the mark up, for a retarget or a label since the
                // read above: GitHub's merge pins the head, not the base or the
                // labels, so this is the last the train can look before the merge
                // lands somewhere. One raised (`r2`, `review`) by a label it didn't
                // join with, recorded or only on its PR yet, leaves as an unsettled
                // one does, its landing mark gone first: the steward settled it
                // without the label, and settles it again with it before it joins
                // again.
                let last = source.pull(&full, pr)?;
                if raised_since_join(store, repo, next.change, &last) {
                    if mark_if_changed(
                        forge,
                        source,
                        config,
                        &full,
                        head.as_str(),
                        Mark::Waiting,
                        RAISED,
                        None,
                    )? == Marked::Capped
                    {
                        capped(stepped, pr, &head);
                    }
                    store.reading()?;
                    store.record(Body::Leave {
                        change: next.change,
                        why: Left::Unready,
                        trunk: None,
                    })?;
                    stepped.unready.push(pr);
                    return Ok(None);
                }
                let base = last.base.name;
                if base != trunk {
                    let why = format!("it targets {base}, not {trunk}");
                    (why.clone(), why)
                } else {
                    let message =
                        Message::new(&last.title, pr, messages.iter().map(String::as_str));
                    match forge.land(&full, pr, head.as_str(), &message)? {
                        PrMerge::Merged => {
                            stepped.landed.push(pr);
                            store.reading()?;
                            ingest::pull(store, source, config, repo, pr)?;
                            if moved(store) {
                                return Ok(None);
                            }
                            return Ok(Some(landing(store, c)));
                        }
                        PrMerge::Refused(why) => {
                            let description = format!("GitHub refused its merge: {why}");
                            (why, description)
                        }
                    }
                }
            }
        }
    };
    // Its head may say it's landing; it isn't, and nothing else may.
    if mark_if_changed(
        forge,
        source,
        config,
        &full,
        head.as_str(),
        Mark::Refused,
        &description,
        None,
    )? == Marked::Capped
    {
        capped(stepped, pr, &head);
    }
    store.reading()?;
    store.record(Body::Leave {
        change: next.change,
        why: Left::Refused,
        trunk: None,
    })?;
    stepped.refused.push(Refused { pr, why });
    Ok(None)
}

/// Takes a PR the train was landing out, unsettled: its head's train status
/// says so first, then the ledger.
#[allow(clippy::too_many_arguments)]
fn unsettled(
    store: &mut Store,
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    full: &str,
    head: &CommitId,
    change: ChangeId,
    pr: u64,
    stepped: &mut Stepped,
) -> Result<(), TrainError> {
    if mark_if_changed(
        forge,
        source,
        config,
        full,
        head.as_str(),
        Mark::Waiting,
        UNSETTLED,
        None,
    )? == Marked::Capped
    {
        capped(stepped, pr, head);
    }
    store.reading()?;
    store.record(Body::Leave {
        change,
        why: Left::Unready,
        trunk: None,
    })?;
    stepped.unready.push(pr);
    Ok(())
}

/// If `change` is now below its class in `store.ledger()` (classed R2 since it
/// joined a mixed candidate), puts it back in alone and returns `true`.
#[allow(clippy::too_many_arguments)]
fn reseat_if_below(
    store: &mut Store,
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    full: &str,
    change: ChangeId,
    pr: u64,
    head: &CommitId,
    stepped: &mut Stepped,
) -> Result<bool, TrainError> {
    if !store
        .ledger()
        .below_class(repo)
        .iter()
        .any(|m| m.change == change)
    {
        return Ok(false);
    }
    if mark_if_changed(
        forge,
        source,
        config,
        full,
        head.as_str(),
        Mark::Waiting,
        BELOW,
        None,
    )? == Marked::Capped
    {
        capped(stepped, pr, head);
    }
    store.reading()?;
    store.record(Body::Leave {
        change,
        why: Left::Below,
        trunk: None,
    })?;
    stepped.reseated.push(pr);
    Ok(true)
}

/// Whether a label raises `change` that it didn't join with: one recorded
/// since ([`conary_core::Ledger::raised_since_join`]), which the step's
/// reseat takes out before each landing unless its landing is open, or one
/// on its PR as `pull` shows it and not recorded yet.
fn raised_since_join(store: &Store, repo: &Repo, change: ChangeId, pull: &PullRequest) -> bool {
    let ledger = store.ledger();
    let joined = ledger.train(repo).map_or(&[][..], |t| t.raised(change));
    ledger
        .raised_since_join(repo)
        .iter()
        .any(|m| m.change == change)
        || pull.raises().iter().any(|l| !joined.contains(l))
}

/// The candidate the repo's train is landing: the green one in flight, or,
/// with none in flight, the last one if it stopped while landing and has
/// changes left. A stopped one's next landing may be open still.
fn landing_candidate(store: &Store, repo: &Repo) -> Option<Candidate> {
    let ledger = store.ledger();
    let train = ledger.train(repo)?;
    match train.in_flight() {
        Some(id) => ledger.candidate(id).filter(|c| c.state == State::Green),
        None => train
            .candidates()
            .last()
            .and_then(|id| ledger.candidate(*id))
            .filter(|c| {
                matches!(c.state, State::Broken { green: true, .. })
                    && c.landed.len() < c.changes.len()
            }),
    }
    .cloned()
}

/// The candidate the repo's train is landing ([`landing_candidate`]), and
/// the PR whose landing it has started and no step has settled: that PR's
/// head says it's landing with the candidate. Its merge may be on trunk,
/// not yet shown, so nothing but a step may take it out meanwhile, nor stop a
/// candidate in flight.
pub(crate) fn open_landing(
    store: &Store,
    source: &dyn Source,
    repo: &Repo,
) -> Result<Option<(Candidate, u64)>, TrainError> {
    open_landing_checked(store, source, repo, &mut |_, _| false)
}

/// [`open_landing`], treating heads where `is_capped(pr, head)` returns
/// `true` (already hit GitHub's 422 status cap for `conary/train`) as settled,
/// and ignoring old revisions that already left the train.
pub(super) fn open_landing_checked(
    store: &Store,
    source: &dyn Source,
    repo: &Repo,
    is_capped: &mut dyn FnMut(u64, &str) -> bool,
) -> Result<Option<(Candidate, u64)>, TrainError> {
    let Some(c) = landing_candidate(store, repo) else {
        return Ok(None);
    };
    let next = &c.changes[c.landed.len()];
    let seated_at_next = store
        .ledger()
        .train(repo)
        .is_some_and(|t| t.joined().contains(next));
    if !seated_at_next {
        return Ok(None);
    }
    let (head, pr) = (head_of(store, next), pr_of(store, next.change));
    if is_capped(pr, head.as_str()) {
        return Ok(None);
    }
    let open = landing_marked(source, &repo.to_string(), head.as_str(), c.id)?;
    Ok(open.then_some((c, pr)))
}

/// Settles the landing of the train's last candidate if it stopped while
/// landing (a change of it left, closed or has a new head, as ingest saw
/// it), before another candidate is built: its next head may say it's
/// landing, from a step that went on to its merge. A merge GitHub shows is
/// recorded, through that candidate. One GitHub took and doesn't show yet,
/// or shows before linking it to its PR, is waited for (`Some`), still the
/// candidate's: nothing is built meanwhile.
/// Otherwise, or once it landed some other way or closed, the head goes to
/// pending, since the candidate isn't landing it any more. Either way its
/// last landing's head is retired ([`retired`]).
#[allow(clippy::too_many_arguments)]
pub(super) fn stopped_landing(
    store: &mut Store,
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    repo: &Repo,
    trunk: &str,
    stepped: &mut Stepped,
    look: &mut Look<'_>,
) -> Result<Option<Now>, TrainError> {
    let Some(c) = landing_candidate(store, repo).filter(|c| c.state != State::Green) else {
        return Ok(None);
    };
    let full = repo.to_string();
    let next = c.changes[c.landed.len()].clone();
    let head = head_of(store, &next);
    if landing_marked(source, &full, head.as_str(), c.id)? {
        let pr = pr_of(store, next.change);
        store.reading()?;
        let (_, pull) = ingest::pulled(store, source, config, repo, pr)?;
        let now = store.ledger().change(next.change).expect("in its train");
        let description = match (now.status(), now.landing.as_ref()) {
            // Through it: retired below, as its last landing.
            (_, Some(l)) if l.candidate == Some(c.id) => None,
            (Status::Landed | Status::Reverted, _) => {
                Some(format!("landed, though not with candidate {}", c.id))
            }
            (Status::Closed, _) => Some(format!("closed, so candidate {} isn't landing it", c.id)),
            (Status::Open, _) => {
                let at = forge
                    .branch(&full, trunk)?
                    .ok_or_else(|| TrainError::NoTrunk(trunk.to_owned()))?;
                if pull.is_merged() || merge_unshown(source, &full, pr, head.as_str(), &c, &at)? {
                    return Ok(Some(Now::Landing {
                        candidate: c.id,
                        landings: vec![Landing {
                            pr,
                            change: next.change,
                            head,
                        }],
                    }));
                }
                Some(format!("candidate {} stopped, so it isn't landing", c.id))
            }
        };
        if let Some(description) = description {
            // Capped, its head may still say it's landing: its own landing
            // mark is capped too, so it never lands on that head.
            clear_landing_mark(
                forge,
                source,
                config,
                &full,
                pr,
                &head,
                &description,
                stepped,
                look,
            )?;
        }
    }
    let c = store
        .ledger()
        .candidate(c.id)
        .expect("the train's candidate")
        .clone();
    retired(store, forge, source, config, &c, stepped, look)?;
    Ok(None)
}

/// Resets an old `Mark::Landing` status back to `Mark::Waiting` unless
/// `(pr, head)` has already hit GitHub's 422 cap for `conary/train`, recording
/// any newly encountered cap in `stepped.capped`.
#[allow(clippy::too_many_arguments)]
fn clear_landing_mark(
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    full: &str,
    pr: u64,
    head: &CommitId,
    description: &str,
    stepped: &mut Stepped,
    look: &mut Look<'_>,
) -> Result<(), TrainError> {
    if !(look.is_capped)(pr, head.as_str())
        && mark_if_changed(
            forge,
            source,
            config,
            full,
            head.as_str(),
            Mark::Waiting,
            description,
            None,
        )? == Marked::Capped
    {
        capped(stepped, pr, head);
    }
    Ok(())
}

/// Why the train took out a PR whose landing mark GitHub refused for good.
pub(super) const CAPPED: &str =
    "its head reached GitHub's 1,000-status cap for the train's status; push a new commit";

/// Tells the step's owner `pr`'s head took no more train statuses.
fn capped(stepped: &mut Stepped, pr: u64, head: &CommitId) {
    if !stepped.capped.iter().any(|c| c.pr == pr) {
        stepped.capped.push(Capped {
            pr,
            head: head.as_str().to_owned(),
        });
    }
}

/// What the train's status on a head it's landing says.
fn landing_with(candidate: CandidateId) -> String {
    format!("landing with candidate {candidate}")
}

/// A green candidate waiting on GitHub to show its next landing.
fn landing(store: &Store, c: &Candidate) -> Now {
    Now::Landing {
        candidate: c.id,
        landings: c.changes[c.landed.len()..]
            .iter()
            .map(|m| Landing {
                pr: pr_of(store, m.change),
                change: m.change,
                head: head_of(store, m),
            })
            .collect(),
    }
}

/// Retires a candidate's last landing: its head's train status goes from
/// landing to pending, saying it landed. Only the head being landed has the
/// success, so another PR at that head (one opened again after a revert,
/// say) lands only through the train again. Each landing is retired before
/// the next head is marked, and before a candidate is finished or built
/// after, so only the last can still say it's landing; a step that stopped
/// first retires it on the next.
pub(super) fn retired(
    store: &Store,
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    c: &Candidate,
    stepped: &mut Stepped,
    look: &mut Look<'_>,
) -> Result<(), TrainError> {
    let Some(last) = c.landed.len().checked_sub(1) else {
        return Ok(());
    };
    let full = c.repo.to_string();
    let last_change = &c.changes[last];
    let pr = pr_of(store, last_change.change);
    let head = head_of(store, last_change);
    if !(look.is_capped)(pr, head.as_str()) && landing_marked(source, &full, head.as_str(), c.id)? {
        let description = format!("landed with candidate {}", c.id);
        // Capped, the head landed still says it's landing: nothing lands on
        // it again but through the train, whose mark on it is capped too.
        clear_landing_mark(
            forge,
            source,
            config,
            &full,
            pr,
            &head,
            &description,
            stepped,
            look,
        )?;
    }
    Ok(())
}

/// Whether a head's train status says it's landing with `candidate`: a
/// step marked it and went on to its merge, which may have happened.
pub(super) fn landing_marked(
    source: &dyn Source,
    full: &str,
    head: &str,
    candidate: CandidateId,
) -> Result<bool, TrainError> {
    // Newest first from GitHub: the context's first status is its latest.
    let landing = landing_with(candidate);
    Ok(source
        .statuses(full, head)?
        .into_iter()
        .find(|s| s.context == CONTEXT)
        .is_some_and(|s| {
            s.state == "success" && s.description.as_deref() == Some(landing.as_str())
        }))
}

/// How far back trunk is read for a merge GitHub hasn't shown: past any
/// candidate's own landings and the few that land outside it meanwhile.
const UNSHOWN: usize = 50;

/// Whether the PR's merge is on trunk already though GitHub doesn't show
/// the PR merged yet: a step took its merge and stopped, or GitHub's answer
/// was lost, before the merge showed. Only a head whose train status says
/// it's landing with this candidate can have been merged by it, and then
/// trunk, read back by first parents to the candidate's base, holds a
/// commit GitHub links to the PR.
pub(super) fn merge_unshown(
    source: &dyn Source,
    full: &str,
    pr: u64,
    head: &str,
    c: &Candidate,
    at: &str,
) -> Result<bool, TrainError> {
    if !landing_marked(source, full, head, c.id)? {
        return Ok(false);
    }
    let mut sha = at.to_owned();
    for _ in 0..UNSHOWN {
        if sha == c.base.as_str() {
            return Ok(false);
        }
        if source.commit_pulls(full, &sha)?.contains(&pr) {
            return Ok(true);
        }
        match source.commit(full, &sha)?.parents.first() {
            Some(parent) => sha = parent.sha.clone(),
            None => return Ok(false),
        }
    }
    Ok(false)
}
