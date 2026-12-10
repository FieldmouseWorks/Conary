//! The train's ledger observations are local inputs, separate from GitHub's
//! word on whether an isolated PR merges, and the step of a train repo's
//! train at the end of its pass ([`step`]).
use super::decide::Decision;
use super::pass::{Pass, Report};
use super::persist::Result;
use super::*;
use conary_core::Store;
use conary_core::ledger::State;
use conary_core::op::Repo;
#[derive(Debug, Clone, Default)]
pub struct TrainState {
    pub seat: Option<Seat>,
    pub held: Option<(String, String)>,
}
#[derive(Debug, Clone)]
pub struct Seat {
    pub head: String,
    pub ahead: u32,
    pub candidate: Option<Candidate>,
}
#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: String,
    pub contains: bool,
    pub landing: bool,
    pub peers: Vec<u64>,
}
/// What a pass of a train repository decided, for the step at its end to
/// look at again ([`step`]): the permissions it granted, and the PRs whose
/// decision saved this pass takes them out of the train (Conary#684).
#[derive(Default)]
pub(super) struct Decided {
    pub granted: Vec<Granted>,
    pub out: Vec<u64>,
}
/// A permission the pass granted a PR of a train repository, for the step
/// at the pass's end to look at again ([`step`]).
pub(super) struct Granted {
    pub facts: Facts,
    pub step: Step,
}
pub(super) fn apply(f: &Facts, decision: Decision) -> Decision {
    let (stage, step, description) = decision;
    let by_train = f.settings.train && f.revision.base == f.default_branch;
    let ready = matches!(
        step,
        Step::Merge | Step::JoinTrain | Step::CloseAlreadyLanded
    );
    if f.queued_merge && f.open && (by_train || !ready) {
        return (
            stage,
            Step::DisableAutoMerge,
            "Take GitHub's queued merge off before proceeding".into(),
        );
    }
    if let Some(seat) = &f.train.seat {
        let stays = by_train
            && seat.head == f.revision.head
            && f.open
            && !f.draft
            && f.paused.is_none()
            && !f.labels.contains(&f.settings.hold_label);
        if !by_train || step != Step::JoinTrain {
            // What couldn't be read just now says nothing about the PR: it
            // keeps its seat, granted nothing, and waits to read again,
            // naming what and why ([`kept`]). A retry of a step that failed
            // takes it out, saying why, as one that failed only for what
            // passes books none (`Pass::run`), and the rest may fail the
            // same way every time: kept, they would stall the train
            // (Conary#678).
            if stays && let Some(unread) = kept(f) {
                return (
                    Stage::None,
                    Step::Wait { until: None },
                    format!("Degraded: {unread}"),
                );
            }
            return (
                stage,
                Step::LeaveTrain,
                format!("{description}; leave the train while unsettled"),
            );
        }
        if seat.head == f.revision.head {
            let text = if let Some(candidate) = &seat.candidate {
                let id: String = candidate.id.chars().take(8).collect();
                if candidate.contains {
                    let peers = candidate
                        .peers
                        .iter()
                        .map(|n| format!("#{n}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(
                        "In the train, {} in candidate {id}{}",
                        if candidate.landing {
                            "landing"
                        } else {
                            "gating"
                        },
                        if peers.is_empty() {
                            String::new()
                        } else {
                            format!(" with {peers}")
                        }
                    )
                } else {
                    format!(
                        "In the train, behind candidate {id}, {} ahead of it",
                        seat.ahead
                    )
                }
            } else if seat.ahead > 0 {
                format!("In the train, {} ahead of it", seat.ahead)
            } else {
                "In the train, next in line".into()
            };
            return (Stage::Train, Step::Wait { until: None }, text);
        }
    }
    if step == Step::JoinTrain
        && let Some((head, why)) = &f.train.held
        && head == &f.revision.head
    {
        return (
            Stage::Train,
            step,
            format!("Held out of the train: {why}; ask to join again"),
        );
    }
    (stage, step, description)
}

/// What a seated PR's decision couldn't read that keeps its seat: the first
/// of its reads that failed or stopped short, when each did only for a cause
/// that passes ([`super::degraded::later`]), or else an answer or record
/// that didn't read. A read GitHub refused, or one cut short by its size,
/// keeps none.
pub(super) fn kept(f: &Facts) -> Option<&super::Degradation> {
    match f.reads.met.first() {
        Some(first) => f
            .reads
            .met
            .iter()
            .all(super::degraded::later)
            .then_some(first),
        None => f.unreadable.first(),
    }
}

/// One step of the repo's train (`crate::train::step`), at the end of a pass
/// that saw to every open PR, under the repository's lock the pass holds:
/// stepping is landing, so it's the landing owner's, and two passes never
/// step at once. It's taken after the PRs, so this pass's joins are in it,
/// and the way the steward takes it: not while the repository is paused, and
/// not when the decision of a PR in the train failed this pass, as it may not
/// be settled any more. A train with nothing in it or in flight, whose last
/// candidate finished, has nothing to step, unless it holds a PR out as red
/// alone: only a step sees that PR's gate pass since.
///
/// The pass decided on each PR before it waited for the locks the step takes,
/// and another writer can hold one for long. So under the repository's train
/// lock it looks again at each permission it `granted` a PR that's seated
/// before stepping, and looks again right before each landing (after the last
/// ledger write ahead of the merge), and doesn't land when one no longer
/// stands. A PR seated without one had its settled status withdrawn by its
/// decision, which the step reads before it lands it.
///
/// A PR whose decision saved this pass is to leave the train (`out`) is
/// taken out by the step itself, whatever its effect could write of that:
/// before anything is built or gated, or, one a green candidate has left to
/// land, in its turn instead of its landing, once a merge GitHub already
/// took of it is settled (`crate::train::Look`). So the revoke GitHub
/// refused it, which its retry still owes, neither merges it nor keeps the
/// train from stepping for the others (Conary#684).
///
/// What a step changes under a PR (it landed, went red, was released,
/// refused or taken out) books that PR's next pass at once, since the train's own statuses
/// start none. A step that fails is said on the reports of the PRs in the
/// train, which books each again; with none to say it on, the pass fails.
pub(super) fn step<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    repo: &Repo,
    data: &Data,
    decided: &Decided,
    store: &mut Store,
    reports: &mut [Report],
) -> Result<()> {
    // Who's seated, and so whose failed decision keeps it from stepping, is
    // read under the repository's train lock, which the step holds throughout
    // without holding the ledger-wide writer lock across GitHub reads.
    crate::train::holding_repo(store, repo, |store| {
        held(pass, github, repo, data, decided, store, reports)
    })?
}

/// Whether `repo`'s train has active work that `step` can act on (not idle
/// and not held by an unseen errored seated PR).
pub(super) fn needs_step(
    ledger: &conary_core::Ledger,
    repo: &Repo,
    out: &[u64],
    reports: &[Report],
) -> bool {
    let Some(train) = ledger.train(repo) else {
        return false;
    };
    let finished = train.candidates().last().is_none_or(|id| {
        ledger
            .candidate(*id)
            .is_some_and(|c| matches!(c.state, State::Finished { .. }))
    });
    if train.joined().is_empty()
        && train.in_flight().is_none()
        && finished
        && ledger.red_alone(repo).is_empty()
    {
        return false;
    }
    // As the steward: a PR in the train whose decision failed, or that
    // keeps its seat on what couldn't be read, may not be settled any more;
    // wait for a clean read rather than landing it or taking it out. One
    // no longer open has no decision to fail. A seated PR in a step's retry
    // is about to leave, and doesn't hold the others' landings for it; nor
    // does one decided out, which the step takes out itself.
    let unseen =
        |pr: u64| !out.contains(&pr) && reports.iter().any(|r| r.pr == pr && r.error.is_some());
    !train
        .joined()
        .iter()
        .filter_map(|m| ledger.change(m.change).map(|c| c.pr))
        .any(unseen)
}

/// [`step`], under the repository's train lock.
fn held<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    repo: &Repo,
    data: &Data,
    Decided { granted, out }: &Decided,
    store: &mut Store,
    reports: &mut [Report],
) -> Result<()> {
    let ledger = store.refresh()?;
    let paused = || pause::read(pass.root, repo).map(|paused| paused.is_some());
    // A paused repository has no step to look again for.
    if !needs_step(ledger, repo, out, reports) || paused()? {
        return Ok(());
    }
    let seated: Vec<u64> = ledger
        .train(repo)
        .map(|t| {
            t.joined()
                .iter()
                .filter_map(|m| ledger.change(m.change).map(|c| c.pr))
                .collect()
        })
        .unwrap_or_default();
    let check_granted = |store: &mut Store,
                         reports: &mut [Report],
                         Granted { facts, step }: &Granted,
                         verify_settled: bool|
     -> bool {
        let pr = facts.number;
        let looked = data.load(pr).and_then(|mut record| {
            super::execute::permission(
                pass,
                github,
                facts,
                step,
                data,
                &mut record,
                &mut Some(&mut *store),
            )?;
            if verify_settled {
                let statuses = github.statuses(&repo.to_string(), &facts.revision.head)?;
                let settled = statuses
                    .iter()
                    .find(|s| s.context == facts.settings.settled_context)
                    .is_some_and(|s| {
                        s.state == "success" && facts.settings.flow_authors.has(s.creator.as_ref())
                    });
                if !settled {
                    return Err(format!(
                        "{} permission was not observed",
                        facts.settings.settled_context
                    )
                    .into());
                }
            }
            Ok(())
        });
        if let Err(error) = looked {
            let mut said = format!("looking again before the train's step: {error}");
            if let Some(withdrawn) = error.downcast_ref::<super::degraded::Withdrawn>()
                && let Err(e) = super::degraded::record(store, repo, pr, &withdrawn.0, |_| false)
            {
                said = format!("{said}; recording it failed: {e}");
            }
            // The look withdrew the grant on GitHub (`execute::permission`),
            // so it no longer stands for the next decision to give again
            // unchanged (Conary#680): that one publishes it afresh.
            let head = &facts.revision.head;
            if let Err(e) = data.load(pr).and_then(|mut record| {
                let current = Grant::new(head, &facts.settings.settled_context);
                let mut changed = record.live.remove(&current);
                changed |= record.demote_live_head(head);
                if changed {
                    data.save(pr, &record)?;
                }
                Ok(())
            }) {
                said = format!("{said}; forgetting its grant failed: {e}");
            }
            if let Some(report) = reports.iter_mut().find(|r| r.pr == pr) {
                report.error = Some(said);
            }
            return false;
        }
        true
    };
    for g in granted {
        if !seated.contains(&g.facts.number) {
            continue;
        }
        if !check_granted(store, reports, g, false) {
            return Ok(());
        }
    }
    // Read last before the step: it merges, which a pause keeps off.
    if paused()? {
        return Ok(());
    }
    let mut stop_err: Option<Box<dyn std::error::Error + Send + Sync>> = None;
    let stepped = pass
        .config
        .evidence
        .as_ref()
        .ok_or_else(|| "the train needs a producer verifier (evidence) to step".into())
        .and_then(|evidence| {
            let settings = crate::train::Settings {
                size: pass.config.settings.train_size.get(),
                require: evidence.require.clone(),
                trust: evidence.trust(&pass.config.settings.producers)?,
            };
            let config = super::ledger::config(&pass.config.settings);
            Ok(crate::train::step_before_land(
                store,
                github,
                github,
                &config,
                repo,
                &settings,
                &mut crate::train::Look {
                    out,
                    before_land: &mut |store, pr| {
                        // Re-check permission after the last ledger write ahead of
                        // this merge so no lock wait comes between the look and
                        // the merge.
                        if let Some(g) = granted.iter().find(|g| g.facts.number == pr)
                            && !check_granted(store, reports, g, true)
                        {
                            return Ok(false);
                        }
                        match paused() {
                            Ok(true) => Ok(false),
                            Ok(false) => Ok(true),
                            Err(e) => {
                                stop_err = Some(e);
                                Ok(false)
                            }
                        }
                    },
                    is_capped: &mut |pr, head| {
                        data.load(pr)
                            .is_ok_and(|record| record.is_capped(head, crate::train::CONTEXT))
                    },
                },
            )?)
        });
    if let Some(err) = stop_err {
        return Err(err);
    }
    match stepped {
        Ok(stepped) => {
            let touched: Vec<u64> = (stepped.conflicts.iter().map(|c| c.pr))
                .chain(stepped.empty.iter().map(|e| e.pr))
                .chain(stepped.red.iter().map(|r| r.pr))
                .chain(stepped.refused.iter().map(|r| r.pr))
                .chain(stepped.landed.iter().copied())
                .chain(stepped.unready.iter().copied())
                .chain(stepped.reseated.iter().copied())
                .chain(stepped.released.iter().copied())
                .chain(stepped.capped.iter().map(|c| c.pr))
                .collect();
            // A head the step met the train status's cap on is recorded, as a
            // join or leave that met it is: no seat stands on it, and it
            // doesn't join again on it.
            for c in &stepped.capped {
                let recorded = data.load(c.pr).and_then(|mut record| {
                    super::status::record_cap(
                        github,
                        &repo.to_string(),
                        c.pr,
                        &c.head,
                        crate::train::CONTEXT,
                        &pass.config.settings.flow_authors,
                        data,
                        &mut record,
                    )
                });
                if let Err(e) = recorded
                    && let Some(report) = reports.iter_mut().find(|r| r.pr == c.pr)
                {
                    report.error = Some(format!("recording its train status cap: {e}"));
                }
            }
            for report in reports.iter_mut().filter(|r| touched.contains(&r.pr)) {
                if let Some(next) = &mut report.next {
                    next.wait_until = Some(pass.now.saturating_add(1));
                }
            }
            for left in &stepped.unread {
                if let Some(report) = reports.iter_mut().find(|r| r.pr == left.pr) {
                    report.error = Some(format!(
                        "reading whether the gate it was red alone in passed since: {}",
                        left.why
                    ));
                }
            }
            Ok(())
        }
        Err(error) => {
            let error: Box<dyn std::error::Error + Send + Sync> = error;
            let said = format!("stepping the train: {error}");
            let mut told = false;
            for report in reports.iter_mut().filter(|r| seated.contains(&r.pr)) {
                report.error = Some(said.clone());
                told = true;
            }
            if told { Ok(()) } else { Err(said.into()) }
        }
    }
}
