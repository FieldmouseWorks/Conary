//! Execute one intention on the freshly read revision.
use super::jobs::{self, Purpose};
use super::pass::LedgerAccess;
use super::persist::{Error, Result};
use super::*;
use conary_core::plugin::Task;
use conary_core::{OpId, Store};

type Effect = std::result::Result<Vec<Failure>, (Failure, Error)>;
#[cfg(test)]
pub(crate) fn act<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    f: &Facts,
    next: &mut Next,
    record: &mut Record,
    data: &Data,
    store: Option<&mut Store>,
) -> Effect {
    let mut access = LedgerAccess::Direct {
        store,
        read: pass.ledger,
    };
    act_with(pass, github, f, next, record, data, &mut access, None)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn act_with<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    f: &Facts,
    next: &mut Next,
    record: &mut Record,
    data: &Data,
    access: &mut LedgerAccess<'_>,
    observed_last: Option<Option<OpId>>,
) -> Effect {
    let kind = failure(&next.step);
    // Cleanup may have replaced StopJob, or the pause may have arrived
    // during classification. Cancellation still precedes every effect.
    if super::pause::cancel(
        pass.root,
        &f.repo,
        f.number,
        record,
        f.labels.contains(&f.settings.hold_label),
    )
    .map_err(|e| (Failure::Stop, e))?
    {
        data.save(f.number, record)
            .map_err(|e| (Failure::Stop, e))?;
    }
    // A pause written since the decision keeps every effect but the ones
    // that vacate from starting, before any permission is granted.
    if !super::pause::vacates(&next.step) {
        super::pause::effect(pass.root, &f.repo, f.number).map_err(|e| (kind, e))?;
    }
    let repo = f.repo.to_string();
    let current = Grant::new(&f.revision.head, &f.settings.settled_context);
    // Revocation is safety critical; cosmetic label failure must never
    // preserve an earlier success, including while a retry is booked.
    record.demote_live_head(&f.revision.head);
    record.cleanup.insert(current.clone());
    data.save(f.number, record)
        .map_err(|e| (Failure::Status, e))?;
    // While a submitted request is unresolved, waiting withdraws future
    // grants; it does not revoke the authority of that request retroactively.
    let text = if matches!(next.step, Step::Wait { .. })
        && record
            .landing
            .iter()
            .chain(&record.pending)
            .any(|l| l.head == f.revision.head && !l.retry && l.permission.is_some())
    {
        crate::ingest::CLEANUP
    } else {
        &next.description
    };
    let mut revoke_all = || -> Result<super::status::Outcome> {
        let prior_capped = revoke_head_grants(
            github,
            &repo,
            f.number,
            &f.revision.head,
            Some(&f.settings.settled_context),
            crate::ingest::CLEANUP,
            &f.settings.flow_authors,
            data,
            record,
        )?;
        let current_outcome = if !super::pass::grants(next, f)
            && !record.is_capped(&f.revision.head, &f.settings.settled_context)
            && f.settled_state.as_deref() == Some("pending")
        {
            // `read::gather` already read `statuses` for this head via `ci::checks`
            // and confirmed the newest settled status by a flow author is
            // already `pending`; skip a second `statuses` GET on non-granting passes.
            record.note_settled_context(&f.revision.head, &f.settings.settled_context);
            let _ = data.record_status(
                f.number,
                &f.revision.head,
                false,
                Some(next.stage),
                text,
                pass.now,
            );
            super::status::Outcome::Skipped
        } else {
            super::status::write(
                github,
                &repo,
                f.number,
                &current.head,
                &current.context,
                false,
                Some(next.stage),
                text,
                &f.settings.flow_authors,
                data,
                record,
            )?
        };
        record.cleanup.remove(&current);
        data.save(f.number, record)?;
        Ok(
            if prior_capped || record.is_settlement_capped(&f.revision.head) {
                super::status::Outcome::Capped
            } else {
                current_outcome
            },
        )
    };
    let revoke = match revoke_all() {
        Ok(outcome) => outcome,
        Err(e) => {
            // Leaving the train takes nothing forward, so a status GitHub won't
            // take doesn't keep a PR in it and stall the train behind it
            // (Conary#678). The status is still owed: the error books it again.
            if next.step == Step::LeaveTrain && access.can_write() {
                let left = leave_train(github, f, data, record, access)
                    .map_err(|e| (Failure::Merge, e))?;
                if left == crate::train::Leaving::LeftCapped {
                    let _ = record_train_cap(github, &repo, f, data, record);
                }
            }
            return Err((Failure::Status, e));
        }
    };
    // A revoke GitHub won't take leaves the head's older success standing:
    // - A seated PR can't keep its seat (the train's landing reads it), so it
    //   leaves via `Step::LeaveTrain` and the pass takes it out.
    // - An unseated PR blocks non-cleanup decisions into `CAP_WAIT` until a
    //   new commit arrives, while vacating cleanups (`cap_allows_cleanup`)
    //   still run so stale queued merges or workers are still cleared.
    let kind = if revoke == super::status::Outcome::Capped && f.train.seat.is_some() {
        if next.step != Step::LeaveTrain {
            next.stage = Stage::None;
            next.step = Step::LeaveTrain;
            next.description = super::status::CAP_WAIT.into();
            next.wait_until = None;
        }
        failure(&next.step)
    } else if revoke == super::status::Outcome::Capped
        && !super::status::cap_allows_cleanup(&next.step)
    {
        wait_for_cap(next);
        return Ok(vec![]);
    } else {
        kind
    };
    if matches!(next.step, Step::Retry { .. }) {
        return Ok(vec![]);
    }
    let mut prepare = || -> Result<bool> {
        let settled = super::pass::grants(next, f);
        let mut scope = || {
            access.with_ledger(true, |ledger| {
                if super::pause::vacates(&next.step) && !settled {
                    super::scope::cleanup(pass, github, f, record, ledger)
                } else {
                    super::scope::current(pass, github, f, record, ledger)
                }
            })?
        };
        scope()?;
        if !stage_matches(f, next.stage) {
            github.stage(&repo, f.number, next.stage, &f.settings.stage_labels)?;
        }
        data.record_label_stage(f.number, next.stage, pass.now)?;
        scope()?;
        if settled {
            if next.step == Step::Merge && f.classified.class == conary_core::Class::R2 {
                return Err("R2 requires exact candidate evidence through the train".into());
            }
            // Every grant, including a seated train's Wait, revalidates
            // after preparatory calls and immediately before publication.
            permission_access(pass, github, f, &next.step, data, record, access)?;
            record.cleanup.insert(current.clone());
            data.save(f.number, record)?;
            let outcome = super::status::write(
                github,
                &repo,
                f.number,
                &f.revision.head,
                &f.settings.settled_context,
                true,
                Some(next.stage),
                &next.description,
                &f.settings.flow_authors,
                data,
                record,
            )?;
            if outcome == super::status::Outcome::Capped {
                return Ok(false);
            }
            permission_access(pass, github, f, &next.step, data, record, access)?;
        }
        Ok(true)
    };
    match prepare() {
        Ok(true) => {}
        Ok(false) => {
            wait_for_cap(next);
            return Ok(vec![]);
        }
        Err(error) => {
            let cleanup = super::ledger::cleanup(
                github,
                &f.repo,
                f.number,
                data,
                record,
                &f.settings.flow_authors,
            );
            return Err((Failure::Status, cleanup.err().unwrap_or(error)));
        }
    }
    let mut capped_in_run = false;
    let mut run = || -> Result<Vec<Failure>> {
        let repo = f.repo.to_string();
        match &next.step {
            Step::Wait { .. } | Step::Retry { .. } => {}

            Step::AskReview(_) => {
                let context = super::passes::context(f, &record.memory);
                match pass
                    .config
                    .review_ask
                    .as_ref()
                    .filter(|a| a.covers(&f.repo))
                {
                    Some(door) => {
                        door.ask(&f.repo, f.number, &f.revision.head, context.as_ref())?
                    }
                    None => {
                        let comment = f.settings.review_adapter.ask(context.as_ref()).ok_or(
                            "the configured review adapter has no comment trigger and no review_ask door covers this repository",
                        )?;
                        github.comment(&repo, f.number, &comment)?;
                    }
                }
                // Asked only once the door said so, or GitHub took the comment.
                record.memory.asked = Some((f.revision.head.clone(), pass.now));
                if record.memory.first_asked.as_ref().map(|(h, _)| h) != Some(&f.revision.head) {
                    record.memory.first_asked = Some((f.revision.head.clone(), pass.now));
                }
            }
            Step::HandFix(kind) => {
                let (problems, handed) = super::handoff::problems(f, *kind)?.into_iter().unzip();
                // A two-pass review's fix round, saved with the job it
                // starts, in the same write: the round it was handed for
                // gets no other, and a restart never hands a third.
                let round =
                    super::passes::fixing(f, &record.memory).filter(|_| *kind == Kind::Findings);
                let job = super::pass::job_id(f, record)?;
                let new = round.is_some_and(|r| record.memory.fix_rounds.insert(r));
                let started = pass.start(
                    f,
                    Purpose::Fix(*kind),
                    Task::Fix {
                        repo,
                        pr: f.number,
                        head: f.revision.head.clone(),
                        problems,
                    },
                    handed,
                    record,
                    data,
                );
                // Not saved with a job, it was never handed.
                if started.is_err()
                    && new
                    && !record.jobs.iter().any(|w| w.job.id == job)
                    && let Some(r) = round
                {
                    record.memory.fix_rounds.remove(&r);
                }
                started?;
            }
            Step::Stuck(why, detail) => {
                // Saved with the job it starts, in the same write: a wake or
                // a restart after this never hands the same loop or stall
                // again.
                let job = super::pass::job_id(f, record)?;
                record.memory.stuck.push(super::Handoff {
                    why: *why,
                    head: f.revision.head.clone(),
                    stage: (*why == super::Stuck::Stall).then_some(next.stage),
                    at: pass.now,
                    job: job.clone(),
                    answered: false,
                });
                let started = pass.start(
                    f,
                    Purpose::Stuck(*why),
                    Task::Job {
                        repo,
                        workdir: ".".into(),
                        prompt: super::stuck::prompt(f, *why, detail),
                        model: None,
                        effort: None,
                    },
                    Vec::new(),
                    record,
                    data,
                );
                // Not saved with a job, it was never made; saved, its job
                // answers for it, launched or not.
                if started.is_err() && !record.jobs.iter().any(|w| w.job.id == job) {
                    record.memory.stuck.retain(|h| h.job != job);
                }
                started?;
            }
            Step::Concede => super::stuck::concede(github, f, record, data, pass.now)?,
            Step::FollowUp => super::followup::file(github, f, record, data, pass.now)?,
            Step::Judge(decided) => {
                // The pass waits, saying why, on a head with no one author.
                let author = f.author.clone()?;
                pass.start(
                    f,
                    Purpose::Judge,
                    Task::Judge {
                        repo,
                        pr: f.number,
                        head: f.revision.head.clone(),
                        against: format!("{}\n{}", f.title, f.description),
                        author,
                        // The reviewer posts on GitHub; no job of the flow's answered as it.
                        reviewers: Vec::new(),
                        why: super::judging::why(record, &f.revision, decided)?,
                        context: f.discussion().context().into(),
                    },
                    Vec::new(),
                    record,
                    data,
                )?;
            }
            Step::Prepare => {
                let checks = super::proofs::selected(f).into_keys().collect();
                let tree = github.tree(&repo, &f.revision.head)?;
                pass.start(
                    f,
                    Purpose::Prepare,
                    Task::Prepare {
                        repo,
                        head: f.revision.head.clone(),
                        tree,
                        checks,
                    },
                    Vec::new(),
                    record,
                    data,
                )?;
            }
            Step::Prove => {
                let checks = super::proofs::selected(f).into_keys().collect();
                let tree = github.tree(&repo, &f.revision.head)?;
                pass.start(
                    f,
                    Purpose::Proof,
                    Task::Proof {
                        repo,
                        head: f.revision.head.clone(),
                        tree,
                        checks,
                    },
                    Vec::new(),
                    record,
                    data,
                )?;
            }
            Step::PostFix(id) => {
                if super::claims::superseded(f, id) {
                    return Err("a later fix superseded this one's answers".into());
                }
                let at = record
                    .jobs
                    .iter()
                    .position(|w| &w.job.id == id && matches!(w.purpose, Purpose::Fix(_)))
                    .ok_or("fix job missing")?;
                super::publish::answers(github, f, record, data, at, pass.now)?;
                record.jobs[at].posted = true;
                if let Some((_, seq_s)) = record.jobs[at].job.id.split_once('-')
                    && let Ok(seq) = seq_s.parse::<u64>()
                {
                    data.mark_job_posted(f.number, seq, pass.now)?;
                }
            }
            Step::PostProof => {
                return Err("proof output awaits independently attested GitHub evidence".into());
            }
            Step::StopJob(id) => {
                let why = if f.paused.is_some() {
                    super::pause::Stop::Paused
                } else if f.labels.contains(&f.settings.hold_label) {
                    super::pause::Stop::Held
                } else {
                    super::pause::Stop::Obsolete
                };
                let work = record
                    .jobs
                    .iter()
                    .find(|w| &w.job.id == id)
                    .ok_or("job missing")?;
                jobs::cancel(work, why)?;
            }
            Step::StartDeferred(names) => {
                super::deferred::begin(pass, github, f, names, record, data)?
            }
            Step::CancelDeferred(dispatch_id) => {
                super::deferred::cancel(github, f, dispatch_id, pass.now, record, data)?
            }
            Step::UpdateBranch => github.update(&repo, f.number, &f.revision.head)?,
            Step::Recover(recovery) => {
                // Defense in depth: single-attempt-attested repositories are
                // structurally forbidden from issuing partial rerun-failed-jobs.
                if !RerunPolicy::for_evidence(pass.config.evidence.as_ref()).permits(recovery) {
                    return Err(
                        "single-attempt attestation cohesion forbids partial rerun-failed-jobs"
                            .into(),
                    );
                }
                let mut asked = next
                    .recovery
                    .clone()
                    .filter(|r| {
                        &r.recovery == recovery
                            && r.head == f.revision.head
                            && r.answer == Answer::Asked
                    })
                    .ok_or("a recovery decided without its record")?;
                // Saved before GitHub is asked: whatever happens next, no
                // event, wake or restart asks again.
                record.memory.recovered.push(asked.clone());
                data.save(f.number, record)?;
                let asking = match recovery {
                    Recovery::Update => github.update(&repo, f.number, &f.revision.head),
                    Recovery::Rerun(run) => github.rerun(&repo, *run),
                    Recovery::RerunFailedJobs(run) => github.rerun_failed_jobs(&repo, *run),
                    Recovery::Rerequest(suite) => github.rerequest(&repo, *suite),
                };
                asked.answer = match asking {
                    Ok(()) => Answer::Accepted,
                    Err(e) if e.unavailable => Answer::Unanswered(e.to_string()),
                    Err(e) => {
                        Answer::Refused(e.said().map_or_else(|| e.to_string(), str::to_owned))
                    }
                };
                let accepted = asked.answer == Answer::Accepted;
                let text = asked.describe();
                *record.memory.recovered.last_mut().expect("pushed above") = asked;
                data.save(f.number, record)?;
                // Nothing on GitHub changes to bring a refusal back: its
                // status says it now.
                if !accepted {
                    super::status::write(
                        github,
                        &repo,
                        f.number,
                        &f.revision.head,
                        &f.settings.settled_context,
                        false,
                        Some(next.stage),
                        &text,
                        &f.settings.flow_authors,
                        data,
                        record,
                    )?;
                    return Ok(vec![Failure::Status]);
                }
            }
            Step::Merge => {
                // The commits its merge squashes, whose trailers its landing
                // commit says, read before the hold: the merge pins them by
                // the head. One whose trailers can't all be read isn't merged
                // without them.
                let base = f.base_tip.as_deref().unwrap_or(&f.revision.base);
                let commits = github.compare_commits(&repo, base, &f.revision.head)?;
                let message = crate::train::Message::new(
                    &f.title,
                    f.number,
                    crate::train::messages(&commits)?.iter().map(String::as_str),
                );
                if !access.can_write() {
                    return Err("landing needs an anchored ledger".into());
                }
                // The hold comes before the last look, at GitHub and at the
                // ledger: waiting for it, however long another writer holds
                // it, is over before anything the merge rests on is read.
                let merged = access
                    .write(|ledger| -> Result<bool> {
                        let merged = ledger.holding(|ledger| -> Result<_> {
                            let same_last = observed_last.is_none_or(|want| {
                                ledger
                                    .ledger()
                                    .by_pr(&f.repo, f.number)
                                    .and_then(conary_core::ledger::Change::last)
                                    == want
                            });
                            if !super::ledger::unchanged(f, ledger) || !same_last {
                                return Ok(None);
                            }
                            // Read back the permission; a refused or lost status write must never merge.
                            let statuses = github.statuses(&repo, &f.revision.head)?;
                            let status = statuses
                                .iter()
                                .find(|s| s.context == f.settings.settled_context)
                                .filter(|s| {
                                    s.state == "success"
                                        && f.settings.flow_authors.has(s.creator.as_ref())
                                })
                                .ok_or_else(|| {
                                    format!(
                                        "{} permission was not observed",
                                        f.settings.settled_context
                                    )
                                })?;
                            // The last look before the merge's intent is saved.
                            permission(
                                pass,
                                github,
                                f,
                                &next.step,
                                data,
                                record,
                                &mut Some(&mut *ledger),
                            )?;
                            super::ledger::begin(f, record)?;
                            let creator = status.creator.as_ref().expect("authenticated above");
                            record.landing.as_mut().expect("saved intent").permission =
                                Some(crate::ingest::Permission {
                                    login: creator.login.clone(),
                                    id: Some(creator.id),
                                    at: status
                                        .created_at
                                        .clone()
                                        .ok_or("permission timestamp unknown")?,
                                    text: status.description.clone(),
                                });
                            data.save(f.number, record)?;
                            Ok(Some(github.land(
                                &repo,
                                f.number,
                                &f.revision.head,
                                &message,
                            )?))
                        })??;
                        let Some(merged) = merged else {
                            return Ok(false);
                        };
                        match merged {
                            crate::train::PrMerge::Merged => {
                                record.landing.as_mut().expect("saved intent").accepted = true;
                                data.save(f.number, record)?;
                            }
                            crate::train::PrMerge::Refused(why) => {
                                record.landing.as_mut().expect("saved intent").permission = None;
                                data.save(f.number, record)?;
                                return Err(why.into());
                            }
                        }
                        super::ledger::reconcile(
                            &pass.config.settings,
                            github,
                            &f.repo,
                            data,
                            ledger,
                            f.number,
                            record,
                        )?;
                        Ok(true)
                    })?
                    .expect("checked can_write above")?;
                if !merged {
                    super::status::write(
                        github,
                        &repo,
                        f.number,
                        &f.revision.head,
                        &f.settings.settled_context,
                        false,
                        None,
                        WITHDRAWN,
                        &f.settings.flow_authors,
                        data,
                        record,
                    )?;
                    return Err("another writer recorded about the PR before its merge".into());
                }
            }
            Step::JoinTrain => {
                if !access.can_write() {
                    return Err("train needs an anchored ledger".into());
                }
                let config = super::ledger::config(&f.settings);
                // Take the repository's train lock before the ledger's lock,
                // keeping the lock order strict with `train::step`.
                let joined = access
                    .write(|store| -> Result<_> {
                        crate::train::holding_repo(store, &f.repo, |store| {
                            store.holding(|store| -> Result<_> {
                                permission(
                                    pass,
                                    github,
                                    f,
                                    &next.step,
                                    data,
                                    record,
                                    &mut Some(&mut *store),
                                )?;
                                let negatives = if f.red_fix && !f.base_held {
                                    None
                                } else {
                                    Some(
                                        pass.config
                                            .evidence
                                            .as_ref()
                                            .ok_or("producer verifier missing")?
                                            .negatives(&pass.config.settings.producers)?,
                                    )
                                };
                                match crate::train::join(
                                    store,
                                    github,
                                    github,
                                    &config,
                                    &f.repo,
                                    f.number,
                                    &f.revision.head,
                                    &record.memory.raised.iter().cloned().collect::<Vec<_>>(),
                                    pass.policy,
                                    negatives.as_ref(),
                                )? {
                                    crate::train::Joined::Capped => {
                                        record_train_cap(github, &repo, f, data, record)?;
                                        Ok(None)
                                    }
                                    joined => Ok(Some(joined)),
                                }
                            })
                        })??
                    })?
                    .expect("checked can_write above")?;
                let Some(joined) = joined else {
                    super::ledger::cleanup(
                        github,
                        &f.repo,
                        f.number,
                        data,
                        record,
                        &f.settings.flow_authors,
                    )?;
                    capped_in_run = true;
                    return Ok(vec![]);
                };
                if !matches!(
                    joined,
                    crate::train::Joined::Joined | crate::train::Joined::Already
                ) {
                    return Err(format!("train did not admit PR: {joined:?}").into());
                }
            }
            Step::LeaveTrain => {
                if !access.can_write() {
                    return Err("train needs an anchored ledger".into());
                }
                if leave_train(github, f, data, record, access)?
                    == crate::train::Leaving::LeftCapped
                {
                    record_train_cap(github, &repo, f, data, record)?;
                }
            }
            Step::DisableAutoMerge => github.disable_auto_merge(&repo, f.number)?,
            Step::CloseAlreadyLanded => github.close(&repo, f.number)?,
            // A request is listed once: a later wait that joins it adds
            // no listing, even where the label has since come off.
            Step::ListOwner(door) => {
                let label = f
                    .settings
                    .owner_label
                    .as_deref()
                    .ok_or("no owner label is set")?;
                let open = record.memory.owner.iter_mut().find(|r| {
                    r.key.door == *door
                        && r.key.pr == f.number
                        && r.key.scope == f.revision.description
                });
                // The decision opened it, so its absence is a bug to
                // surface, never a listing to skip or repeat.
                let request = open.ok_or("no owner request is open for this listing")?;
                if !request.listed {
                    github.owner(&repo, f.number, label)?;
                    request.listed = true;
                    if !f.labels.iter().any(|l| l == label) {
                        record.memory.labelled = true;
                    }
                }
            }
        }
        Ok(vec![kind, Failure::Status])
    };
    let result = run();
    if result.is_err() {
        if let Err(error) = super::ledger::cleanup(
            github,
            &f.repo,
            f.number,
            data,
            record,
            &f.settings.flow_authors,
        ) {
            return Err((Failure::Status, error));
        }
    } else if capped_in_run {
        wait_for_cap(next);
    } else {
        record.cleanup.remove(&current);
        if next.step != Step::Merge && super::pass::grants(next, f) {
            record.live.insert(current);
        }
    }
    result.map_err(|error| (kind, error))
}

fn stage_matches(f: &Facts, stage: Stage) -> bool {
    let labels = &f.settings.stage_labels;
    let want = labels.label(stage);
    want.is_none_or(|w| f.labels.iter().any(|l| l.eq_ignore_ascii_case(w)))
        && f.labels
            .iter()
            .filter(|l| labels.owns(l))
            .all(|l| want.is_some_and(|w| l.eq_ignore_ascii_case(w)))
}

fn wait_for_cap(next: &mut Next) {
    next.stage = Stage::None;
    next.step = Step::Wait { until: None };
    next.description = super::status::CAP_WAIT.into();
    next.wait_until = None;
}
fn failure(step: &Step) -> Failure {
    match step {
        Step::UpdateBranch | Step::Recover(Recovery::Update) => Failure::Update,
        Step::Recover(_) => Failure::Rerun,
        Step::Merge | Step::JoinTrain | Step::LeaveTrain => Failure::Merge,
        Step::CloseAlreadyLanded => Failure::Close,
        Step::AskReview(_) => Failure::Post,
        Step::PostFix(_) | Step::Concede | Step::FollowUp => Failure::Answer,
        Step::Prepare | Step::Prove | Step::PostProof => Failure::Build,
        Step::HandFix(_) | Step::Judge(_) | Step::Stuck(..) => Failure::Job,
        Step::StopJob(_) => Failure::Stop,
        Step::StartDeferred(_) | Step::CancelDeferred(_) => Failure::Deferred,
        _ => Failure::Status,
    }
}

/// The ledger as it stands now, for a permission's look: the store caught up
/// on what other writers recorded since its last write, or the one `read`.
fn now<'a>(
    store: &'a mut Option<&mut Store>,
    read: Option<&'a conary_core::Ledger>,
) -> Result<Option<&'a conary_core::Ledger>> {
    match store {
        Some(store) => Ok(Some(store.refresh()?)),
        None => Ok(read),
    }
}

/// What a withdrawn permission's status says.
const WITHDRAWN: &str = "Permission inputs changed; read the PR again";

/// Every look at what `step` is permitted on, which withdraws the permission
/// if one fails. No wait for the ledger's lock may come between these looks
/// and the effect they permit: an effect that needs the lock takes its hold
/// first and looks under it, and here the last wait for it comes before the
/// evidence, the scope, the approval and the pause are last read.
#[allow(clippy::too_many_arguments)]
fn permission_access<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    f: &Facts,
    step: &Step,
    data: &Data,
    record: &mut Record,
    access: &mut LedgerAccess<'_>,
) -> Result<()> {
    if let Some(store) = access.direct_store() {
        return permission(pass, github, f, step, data, record, store);
    }
    let result = (|| -> Result<()> {
        access.with_ledger(true, |l| super::scope::current(pass, github, f, record, l))??;
        authorize_permission(pass, github, f, step)?;
        access.with_ledger(true, |l| super::scope::current(pass, github, f, record, l))??;
        approve_and_pause(pass, github, f)
    })();
    finish_permission(github, f, data, record, result)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn permission<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    f: &Facts,
    step: &Step,
    data: &Data,
    record: &mut Record,
    store: &mut Option<&mut Store>,
) -> Result<()> {
    let result = (|| -> Result<()> {
        super::scope::current(pass, github, f, record, now(store, pass.ledger)?)?;
        let ledger = now(store, pass.ledger)?;
        authorize_permission(pass, github, f, step)?;
        super::scope::current(pass, github, f, record, ledger)?;
        approve_and_pause(pass, github, f)
    })();
    finish_permission(github, f, data, record, result)
}

fn authorize_permission<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    f: &Facts,
    step: &Step,
) -> Result<()> {
    // Read again only to act on: a read or lookup that degrades here
    // withdraws permission as `Withdrawn` so callers record it.
    super::evidence::authorize(pass, github, f, step, &mut Default::default()).map_err(|e| {
        match e.downcast_ref::<super::evidence::CantTell>() {
            Some(cant) => {
                Box::new(super::degraded::Withdrawn(vec![cant.0.clone()])) as super::persist::Error
            }
            None => e,
        }
    })
}

fn approve_and_pause<G: Write>(pass: &Pass<'_>, github: &G, f: &Facts) -> Result<()> {
    if super::approval::required(f)
        && !super::approval::approved(pass, github, f).map_err(|e| {
            if e.is::<crate::ApiError>() {
                Box::new(super::degraded::Withdrawn(vec![super::Degradation {
                    what: super::Degraded::Read {
                        read: super::Reading::Reviews,
                    },
                    why: super::degraded::why(&*e),
                    since: None,
                }])) as super::persist::Error
            } else {
                e
            }
        })?
    {
        return Err("An authorized person's scoped approval was withdrawn".into());
    }
    // Read last: the scope, evidence and approval reads above can all
    // race a pause. This also validates a status just published.
    super::pause::effect(pass.root, &f.repo, f.number)
}

fn finish_permission<G: Write>(
    github: &G,
    f: &Facts,
    data: &Data,
    record: &mut Record,
    result: Result<()>,
) -> Result<()> {
    if result.is_err() {
        record.demote_live_head(&f.revision.head);
        record
            .cleanup
            .insert(Grant::new(&f.revision.head, &f.settings.settled_context));
        data.save(f.number, record)?;
        revoke_head_grants(
            github,
            &f.repo.to_string(),
            f.number,
            &f.revision.head,
            None,
            WITHDRAWN,
            &f.settings.flow_authors,
            data,
            record,
        )?;
    }
    result
}

/// Revokes recorded cleanup grants for `head`, optionally skipping
/// `exclude_context`, removing and saving each entry only after revocation
/// succeeds (or hits the permanent status cap).
#[allow(clippy::too_many_arguments)]
fn revoke_head_grants<G: Write>(
    github: &G,
    repo: &str,
    pr: u64,
    head: &str,
    exclude_context: Option<&str>,
    text: &str,
    authors: &crate::account::Accounts,
    data: &Data,
    record: &mut Record,
) -> Result<bool> {
    let grants: Vec<Grant> = record
        .cleanup
        .iter()
        .filter(|g| g.head == head && exclude_context != Some(g.context.as_str()))
        .cloned()
        .collect();
    let mut capped = false;
    for grant in grants {
        let outcome = super::status::write(
            github,
            repo,
            pr,
            &grant.head,
            &grant.context,
            false,
            None,
            text,
            authors,
            data,
            record,
        )?;
        capped |= outcome == super::status::Outcome::Capped;
        record.cleanup.remove(&grant);
        data.save(pr, record)?;
    }
    Ok(capped)
}

fn leave_train<G: Write>(
    github: &G,
    f: &Facts,
    data: &Data,
    record: &Record,
    access: &mut LedgerAccess<'_>,
) -> Result<crate::train::Leaving> {
    let config = super::ledger::config(&f.settings);
    Ok(access
        .write(|store| {
            crate::train::leave_checked(
                store,
                github,
                github,
                &config,
                &f.repo,
                f.number,
                conary_core::op::Left::Unready,
                &mut |pr, head| is_train_capped(data, f.number, record, pr, head),
            )
        })?
        .expect("checked can_write above")?)
}

fn record_train_cap<G: Write>(
    github: &G,
    repo: &str,
    f: &Facts,
    data: &Data,
    record: &mut Record,
) -> Result<()> {
    super::status::record_cap(
        github,
        repo,
        f.number,
        &f.revision.head,
        crate::train::CONTEXT,
        &f.settings.flow_authors,
        data,
        record,
    )
}

fn is_train_capped(data: &Data, current_pr: u64, current: &Record, pr: u64, head: &str) -> bool {
    if pr == current_pr {
        current.is_capped(head, crate::train::CONTEXT)
    } else {
        data.load(pr)
            .is_ok_and(|record| record.is_capped(head, crate::train::CONTEXT))
    }
}
