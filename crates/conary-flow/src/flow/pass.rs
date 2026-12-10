//! The shared pass entry for CLI passes and event kicks.
mod access;
mod start;
use super::jobs::Launch;
use super::persist::Result;
use super::*;
pub(super) use access::LedgerAccess;
use conary_core::op::Repo;
use conary_core::{Policy, Store};
use serde::Serialize;
use std::path::Path;

#[derive(Debug, Serialize)]
pub struct Report {
    pub repo: Repo,
    pub pr: u64,
    #[serde(flatten)]
    pub next: Option<Next>,
    pub error: Option<String>,
    pub owner_approval: Option<String>,
    /// The revision the decision was made on, once the PR was read.
    pub revision: Option<Revision>,
}

pub struct Pass<'a> {
    pub config: &'a Config,
    pub policy: &'a Policy,
    pub root: &'a Path,
    pub launcher: &'a dyn Launch,
    pub now: u64,
    pub dry_run: bool,
    pub ledger: Option<&'a conary_core::Ledger>,
}
impl Pass<'_> {
    pub fn run<G: Write>(
        &self,
        github: &G,
        repo: &Repo,
        only: Option<u64>,
        store: Option<&mut Store>,
    ) -> Result<Vec<Report>> {
        let mut access = LedgerAccess::Direct {
            store,
            read: self.ledger,
        };
        self.run_with(github, repo, only, &mut access)
    }

    pub(crate) fn run_anchored<'a, G: Write>(
        &self,
        github: &G,
        repo: &Repo,
        only: Option<u64>,
        kept: &'a conary_core::Kept,
        public: &'a ed25519_dalek::VerifyingKey,
        write: Option<access::WriteHook<'a>>,
    ) -> Result<Vec<Report>> {
        let mut access = LedgerAccess::OnDemand {
            kept,
            public,
            write,
            fatal: None,
        };
        let result = self.run_with(github, repo, only, &mut access);
        if let Some(err) = access.take_fatal() {
            return Err(err);
        }
        result
    }

    fn run_with<G: Write>(
        &self,
        github: &G,
        repo: &Repo,
        only: Option<u64>,
        access: &mut LedgerAccess<'_>,
    ) -> Result<Vec<Report>> {
        self.config.settings.validate_stage_labels()?;
        self.config.settings.validate_red_fix_branch()?;
        self.config.settings.validate_settled_context()?;
        self.config.settings.validate_proof_names()?;
        self.config.settings.review_adapter.validate()?;
        // Said once a pass, so the journal shows it: each PR that needs the
        // keys waits on it, named ([`super::evidence::unread_keys`]).
        if let Err(why) = self.config.settings.producers.keys() {
            eprintln!("flow: {repo}: producer keys don't read: {why}");
        }
        self.config.settings.deferred.validate(
            &self.config.settings,
            self.config.evidence.as_ref().map(|e| e.negative.as_str()),
        )?;
        let data = if self.dry_run {
            None
        } else {
            Some(Data::open(self.root, repo)?)
        };
        let mut recovery = Vec::new();
        // The PRs whose cleanup failed only for what passes
        // (`degraded::passes`).
        let mut passing = std::collections::BTreeSet::new();
        // Records owning deferred dispatches, for those whose PR is closed.
        let mut owning = Vec::new();
        // Seated PRs whose grant waits for their decision this pass, which
        // may give it again unchanged ([`renews`]); withdrawn before the
        // train steps if it doesn't.
        let mut held_over = std::collections::BTreeSet::new();
        let mut errored_recovery = std::collections::BTreeSet::new();
        let mut checked_open = Vec::new();
        if let Some(data) = &data {
            super::retire::remember(data, &self.config.settings)?;
            checked_open = data.open_records(only)?;
            for &pr in &checked_open {
                let result: Result<()> = (|| {
                    let mut record = data.load(pr)?;
                    if !record.dispatches.is_empty() {
                        owning.push(pr);
                    }
                    // The repository's off switch reaches every owned worker,
                    // even when its PR closed or a later GitHub read fails.
                    let cancelled = super::pause::cancel(self.root, repo, pr, &mut record, false)
                        .and_then(|changed| {
                            if changed {
                                data.save(pr, &record)
                            } else {
                                Ok(())
                            }
                        });
                    let reconciled = access.reconcile(
                        &self.config.settings,
                        github,
                        repo,
                        data,
                        pr,
                        &mut record,
                    )?;
                    // Selected PRs withdraw their last valid grant even if a
                    // new read fails. An unrelated live permission is kept
                    // only while its PR reads open: a read that fails
                    // withdraws it, and is a degraded read of the PR.
                    let selected = only.is_none_or(|n| n == pr);
                    let mut unread = None;
                    let closed = !selected
                        && !record.live.is_empty()
                        && match github.pull(&repo.to_string(), pr) {
                            Ok(p) => p.state != "open",
                            Err(e) => {
                                unread = Some(super::Degradation {
                                    what: super::Degraded::Read {
                                        read: super::Reading::Pull,
                                    },
                                    why: super::degraded::why(&e),
                                    since: None,
                                });
                                true
                            }
                        };
                    // A seated PR's grant waits for its decision, which reads
                    // it afresh (Conary#680); any other's is withdrawn now.
                    if selected
                        && cancelled.is_ok()
                        && reconciled.is_ok()
                        && seat_granted(&record, &self.config.settings.settled_context)
                    {
                        held_over.insert(pr);
                    } else if selected || closed {
                        super::ledger::withdraw_live(pr, data, &mut record)?;
                    }
                    let recorded = match unread {
                        Some(unread) => {
                            access.record_degraded(repo, pr, &[unread], |_| false, None)?
                        }
                        None => Ok(()),
                    };
                    let cleaned = super::ledger::cleanup(
                        github,
                        repo,
                        pr,
                        data,
                        &mut record,
                        &self.config.settings.flow_authors,
                    );
                    // A cancellation/read error must not preserve a live
                    // permission: revocation and cleanup still run above.
                    cancelled.and(reconciled).and(recorded).and(cleaned)
                })();
                halt(github)?;
                if let Some(err) = access.take_fatal() {
                    return Err(err);
                }
                if let Err(error) = result {
                    if super::degraded::passes(&*error) {
                        passing.insert(pr);
                    }
                    errored_recovery.insert(pr);
                    recovery.push((pr, error.to_string()));
                }
            }
        }
        let mut pulls = github.pulls(&repo.to_string(), crate::api::Pulls::Open)?;
        // No decision reads a PR that isn't open: its deferred runs are
        // stopped here, paused or not, since it can land nothing.
        if let Some(data) = &data {
            for pr in owning
                .into_iter()
                .filter(|pr| !pulls.iter().any(|p| p.number == *pr))
            {
                let result = data.load(pr).and_then(|mut record| {
                    super::deferred::abandon(
                        github,
                        &repo.to_string(),
                        pr,
                        &mut record,
                        data,
                        &self.config.settings.deferred,
                        self.now,
                    )
                });
                halt(github)?;
                if let Err(error) = result {
                    errored_recovery.insert(pr);
                    recovery.push((pr, format!("stopping its deferred runs: {error}")));
                }
            }
            let open_prs: std::collections::BTreeSet<u64> =
                pulls.iter().map(|p| p.number).collect();
            data.reconcile_open_set(&open_prs, &checked_open, &errored_recovery, self.now)?;
        }
        // Proof slots, train joins and dry runs' virtual slots go in line.
        pulls.sort_by_key(|p| {
            super::Rank::of(&self.config.settings, &self.config.trusted_authors, p)
        });
        // The repository's timed proofs, read once: each decision sizes its
        // proof's deadline from them, and a real pass adds what it timed.
        let mut durations = super::durations::read(self.root, repo).map_err(|e| e.to_string());
        let mut occupancy = super::occupancy::Occupancy::read(self.root, repo, &pulls, self.now);
        access.with_ledger(false, |ledger| {
            occupancy.discover(self, github, repo, ledger, &durations);
        })?;
        halt(github)?;
        // What half-worked for a PR this pass doesn't visit is recorded
        // now; a visited PR's once its revision is.
        if !self.dry_run && access.can_write() {
            for pull in pulls.iter().filter(|p| only.is_some_and(|n| n != p.number)) {
                let recorded = access
                    .write(|store| occupancy.record(store, repo, pull.number))
                    .ok()
                    .flatten();
                if let Some(err) = access.take_fatal() {
                    return Err(err);
                }
                if let Some(Err(e)) = recorded {
                    recovery.push((pull.number, format!("recording what degraded: {e}")));
                }
            }
        }
        let mut reports = Vec::new();
        let stepping = self.config.settings.train && only.is_none();
        let mut decided = super::train::Decided::default();
        for pull in pulls
            .into_iter()
            .filter(|p| only.is_none_or(|n| n == p.number))
        {
            let pr = pull.number;
            let mut report = Report {
                repo: repo.clone(),
                pr,
                next: None,
                error: None,
                owner_approval: None,
                revision: None,
            };
            let result: Result<()> = (|| {
                if !occupancy.readable(pr) {
                    // Its record didn't read: nothing in it counts, and
                    // nothing is written over it.
                    let recorded = if !self.dry_run {
                        access.record_degraded(
                            repo,
                            pr,
                            occupancy.degraded(pr),
                            |w| occupancy.again(pr, w),
                            None,
                        )?
                    } else {
                        Ok(())
                    };
                    let next = access.with_ledger(false, |ledger| {
                        super::degraded::waiting(
                            occupancy.degraded(pr),
                            |w| occupancy.again(pr, w),
                            super::Rank::of(
                                &self.config.settings,
                                &self.config.trusted_authors,
                                &pull,
                            )
                            .level,
                            ledger,
                            repo,
                            pr,
                        )
                    })?;
                    report.revision = Some(Revision::from(&pull));
                    // An error books the pass again, to read it again.
                    report.error = Some(match recorded {
                        Ok(()) => next.description.clone(),
                        Err(e) => format!("{}; recording it failed: {e}", next.description),
                    });
                    report.next = Some(next);
                    return Ok(());
                }
                let mut record = match &data {
                    Some(data) => data.load(pr)?,
                    None => Data::read(self.root, repo, pr)?,
                };
                let read = super::read::read_with_record(
                    github,
                    repo,
                    pr,
                    self.policy,
                    self.config.settings(),
                    &self.config.trusted_authors,
                    Some(&record),
                );
                // A read that met the limit is no fact: nothing is decided
                // on it, not even that it degraded.
                halt(github)?;
                // Cancellation is independent of whichever intention wins
                // below, and precedes hydration's deadline bookkeeping. A
                // held PR is read in full, so a hold whose read fails still
                // stops its work, by the label the open list showed.
                let hold = &self.config.settings.hold_label;
                let held = match &read {
                    Ok(facts) => facts.labels.contains(hold),
                    Err(_) => pull.labels.iter().any(|l| l.name == *hold),
                };
                if let Some(data) = &data
                    && super::pause::cancel(self.root, repo, pr, &mut record, held)?
                {
                    data.save(pr, &record)?;
                }
                let mut facts = match read {
                    Ok(facts) => facts,
                    Err(e) => {
                        return self.stopped(
                            access,
                            data.as_ref(),
                            &pull,
                            &mut record,
                            &mut report,
                            (e.met(), &e.reads.answered),
                            &e,
                            None,
                        );
                    }
                };
                super::approval::labeller(github, &mut facts, &record.memory);
                // Each step that asks GitHub is checked before what's
                // written after it.
                halt(github)?;
                facts.stuck_role = self.config.plugins.job.is_some();
                report.revision = Some(facts.revision.clone());
                let before = (record.failed, record.failed_why.clone());
                let cleanup = recovery.iter().find(|(number, _)| *number == pr);
                if let Some((_, error)) = cleanup {
                    // Keep advancing strikes while cleanup blocks effects.
                    record.failed = Some(Failure::Status);
                    record.failed_why = Some(error.clone());
                    report.error = Some(error.clone());
                }
                access.with_ledger(false, |ledger| {
                    super::ledger::raised(&mut facts, &mut record.memory, ledger);
                })?;
                let mut observed_last = if !self.dry_run {
                    access.classify(self, github, &mut facts, &mut record)?
                } else {
                    None
                };
                halt(github)?;
                let hydrated = super::observe::hydrate(&mut facts, &record, self.now, self.dry_run);
                facts.unreadable.extend(super::evidence::unread_keys(
                    &facts,
                    self.config.evidence.as_ref(),
                ));
                // What half-worked reading its answers, when occupancy read
                // them and when this decision did: recorded even when the
                // read failed otherwise.
                let read = occupancy.met(pr, &facts.unreadable);
                if !self.dry_run
                    && let Err(e) = access.record_degraded(
                        repo,
                        pr,
                        &read,
                        |w| occupancy.again(pr, w),
                        Some(&mut observed_last),
                    )?
                {
                    report.error = Some(format!("recording what degraded: {e}"));
                }
                hydrated?;
                facts.dispatches.clone_from(&record.dispatches);
                let seen = super::deferred::hydrate(
                    github,
                    &mut facts,
                    self.config.evidence.as_ref(),
                    self.now,
                )?;
                super::uncertain::hydrate(github, &mut facts, self.config.evidence.as_ref());
                super::proved::hydrate(
                    github,
                    &mut facts,
                    self.config.evidence.as_ref(),
                    &mut record.proved,
                );
                halt(github)?;
                if !self.dry_run
                    && seen.apply(&mut record)
                    && let Some(data) = &data
                {
                    data.save(pr, &record)?;
                    facts.dispatches.clone_from(&record.dispatches);
                }
                if let (Some(data), Ok(timed)) = (&data, &mut durations)
                    && timed.fold(&facts.proof_data.ran)
                {
                    super::durations::save(data, timed)?;
                }
                super::durations::apply(&mut facts, &durations);
                super::proofs::tree(github, &mut facts);
                // Read afresh before each PR's decision: a pause written
                // during the pass stops the PRs after it.
                facts.paused = match super::pause::read(self.root, repo) {
                    Ok(paused) => {
                        facts.reads.answered(super::Reading::Pause);
                        paused.filter(|p| p.covers(pr))
                    }
                    Err(e) => {
                        let found = super::Degradation {
                            what: super::Degraded::Read {
                                read: super::Reading::Pause,
                            },
                            why: super::degraded::why(&*e),
                            since: None,
                        };
                        let mut met = vec![found];
                        met.extend(facts.reads.met.iter().cloned());
                        return self.stopped(
                            access,
                            data.as_ref(),
                            &pull,
                            &mut record,
                            &mut report,
                            (met, &facts.reads.answered),
                            &*e,
                            Some(&mut observed_last),
                        );
                    }
                };
                occupancy.apply(&mut facts, self.now)?;
                access.with_ledger(false, |ledger| {
                    if let Some(ledger) = ledger {
                        super::observe::train(&mut facts, ledger);
                    }
                })?;
                // Unless it keeps a seated PR in its train: GitHub couldn't be
                // asked just now, which says nothing of the PR, and a retry
                // would take it out (Conary#678). Its error books the next
                // pass, which cleans up again.
                if cleanup.is_some() && passing.contains(&pr) && facts.train.seat.is_some() {
                    (record.failed, record.failed_why) = before;
                }
                super::observe::issuances(&mut facts, &record.memory);
                facts.failed = record.failed.take();
                facts.failed_why = record.failed_why.take();
                facts.succeeded = std::mem::take(&mut record.succeeded);
                // Every read the decision is made on was answered.
                halt(github)?;
                let approved = facts.owner_approved;
                facts.judge_reason =
                    super::approval::judge_reason(&record, &facts.revision, self.now);
                let (mut next, memory) = next(&facts, &record.memory, self.now);
                next.switches =
                    super::switches::holding(self, &facts, &record.memory, &next, self.now);
                record.memory = memory;
                if super::proofs::slotted(&next) {
                    let ahead = super::proofs::ahead(&facts);
                    if ahead > 0 {
                        next.stage = Stage::ProofSlot;
                        next.step = Step::Wait { until: None };
                        next.proof = None;
                        next.description = format!(
                            "Waiting for a full plugin proof slot ({ahead} ahead{})",
                            super::proofs::held_by(&facts)
                        );
                    }
                }
                if record
                    .landing
                    .iter()
                    .chain(&record.pending)
                    .any(|l| !l.retry)
                {
                    next.stage = Stage::Merge;
                    next.step = Step::Wait { until: None };
                    next.description =
                        "Waiting to reconcile the submitted merge with the ledger".into();
                }
                if next.step == Step::Merge && facts.classified.class == conary_core::Class::R2 {
                    next.stage = Stage::Train;
                    next.step = Step::Wait { until: None };
                    next.description =
                        "R2 landing requires the merge train and exact candidate evidence".into();
                }
                // A degraded record, answer or mark counts as failed: the PR
                // waits on it, granted nothing.
                let failed = super::degraded::failing(&read, &facts.reads);
                super::degraded::wait(&mut next, &failed);
                let mut looked = std::collections::BTreeSet::new();
                // The reads it went on past, or that stopped short, have
                // each held what they were for failed already.
                let mut lookups = facts.reads.met.clone();
                let mut cant_tell = false;
                if grants(&next, &facts)
                    && let Err(why) = if !access.can_write()
                        && (!self.dry_run || !access.has_ledger())
                    {
                        Err("landing permission requires an anchored ledger".into())
                    } else {
                        super::evidence::authorize(self, github, &facts, &next.step, &mut looked)
                    }
                {
                    if let Some(cant) = why.downcast_ref::<super::evidence::CantTell>() {
                        cant_tell = super::degraded::later(&cant.0);
                        if !lookups.iter().any(|l| l.what == cant.0.what) {
                            lookups.push(cant.0.clone());
                        }
                    }
                    next.step = Step::Wait { until: None };
                    next.stage = Stage::Proof;
                    next.description = why.to_string().chars().take(140).collect();
                }
                // Nor is permission decided on a lookup the limit cut short.
                halt(github)?;
                let again = |what: &super::Degraded| {
                    looked.contains(what) || facts.reads.answered.contains(what)
                };
                if !self.dry_run
                    && let Err(e) = access.record_degraded(
                        repo,
                        pr,
                        &lookups,
                        again,
                        Some(&mut observed_last),
                    )?
                {
                    report.error = Some(format!("recording what degraded: {e}"));
                }
                access.with_ledger(false, |ledger| {
                    super::degraded::name(
                        &mut next,
                        &read,
                        lookups,
                        |w| occupancy.again(pr, w) || again(w),
                        ledger,
                        repo,
                        pr,
                    );
                })?;
                // A record, answer or mark that didn't read — or a read or
                // lookup that couldn't be made just now, which kept a seated
                // train PR from its grant (`train::kept`) — books the pass
                // again to read it again, and keeps the train from stepping
                // while it can't be read.
                let seated_degraded = facts.train.seat.is_some()
                    && !grants(&next, &facts)
                    && !matches!(next.step, Step::LeaveTrain)
                    && (super::train::kept(&facts).is_some() || cant_tell);
                if (!failed.is_empty() || seated_degraded) && report.error.is_none() {
                    report.error = Some(next.description.clone());
                }
                if let Step::HandFix(kind) = next.step
                    && let Err(why) = super::handoff::problems(&facts, kind)
                {
                    super::recover::unhanded(&mut next, why);
                }
                if let Step::Judge(_) = next.step
                    && let Err(why) = &facts.author
                {
                    super::recover::unhanded(&mut next, why.clone());
                }
                if let Some(kind) = plugin_kind(&next.step)
                    && self.path(kind).is_none()
                {
                    super::recover::unhanded(&mut next, format!("No plugin configured for {kind}"));
                }
                super::recover::handed(&mut next);
                if super::approval::required(&facts) && !approved {
                    report.owner_approval =
                        Some(super::approval::owner_approval(repo, pr, &facts.revision));
                }
                // A head that already hit GitHub's permanent 1,000-status cap
                // cannot be granted landing or train permission, and when
                // `review-settled` is capped an older `success` status can
                // remain visible: block non-cleanup steps until a new commit
                // arrives, or vacate its train seat so it does not stall other
                // PRs.
                if (grants(&next, &facts) && super::status::blocked_by_cap(&record, &facts, &next))
                    || (record.is_settlement_capped(&facts.revision.head)
                        && !super::status::cap_allows_cleanup(&next.step))
                {
                    next.stage = Stage::None;
                    next.step = if facts.train.seat.is_some() {
                        Step::LeaveTrain
                    } else {
                        Step::Wait { until: None }
                    };
                    next.description = super::status::CAP_WAIT.into();
                    next.wait_until = None;
                }
                // The seat's grant given again unchanged stands: nothing is
                // withdrawn or published, so nothing acts, and the train's
                // step looks again before it steps and before each landing
                // (Conary#680). Any other decision withdraws what's held over
                // first, as the pass's start did. A withdrawal that fails is
                // the effect's failure, once the decision is saved and its
                // effect taken: a decision made is saved whatever a write
                // then does, and a PR decided out of its train still leaves.
                let mut withdrawal: Result<()> = Ok(());
                let renewed = held_over.remove(&pr)
                    && (report.error.is_none() && renews(&record, &facts, &next) || {
                        if let Some(data) = &data {
                            withdrawal = super::ledger::withdraw_live(pr, data, &mut record)
                                .and_then(|()| {
                                    super::ledger::cleanup(
                                        github,
                                        repo,
                                        pr,
                                        data,
                                        &mut record,
                                        &self.config.settings.flow_authors,
                                    )
                                });
                        }
                        false
                    });
                report.next = Some(next.clone());
                record.decision = Some(next.clone());
                if let Some(data) = &data {
                    // Save observations before executing. Never act using the previous Memory.
                    data.save(pr, &record)?;
                    if next.step == Step::LeaveTrain {
                        decided.out.push(pr);
                    }
                    // A renewed seat whose train label someone took off or
                    // changed has it put back, alone: the label grants
                    // nothing, but the tools that read the labels act on it.
                    let effect = if renewed && labelled(&facts) {
                        data.record_label_stage(pr, Stage::Train, self.now)?;
                        Ok(Vec::new())
                    } else if renewed {
                        github
                            .stage(
                                &repo.to_string(),
                                pr,
                                Stage::Train,
                                &facts.settings.stage_labels,
                            )
                            .map(|()| {
                                let _ = data.record_label_stage(pr, Stage::Train, self.now);
                                Vec::new()
                            })
                            .map_err(|e| (Failure::Status, Box::new(e) as super::persist::Error))
                    } else {
                        let acted = super::execute::act_with(
                            self,
                            github,
                            &facts,
                            &mut next,
                            &mut record,
                            data,
                            access,
                            observed_last,
                        );
                        // A revoke GitHub won't take sends a seat out.
                        if next.step == Step::LeaveTrain && !decided.out.contains(&pr) {
                            decided.out.push(pr);
                        }
                        match withdrawal {
                            Err(e) if acted.is_ok() => Err((Failure::Status, e)),
                            _ => acted,
                        }
                    };
                    if access.has_fatal() {
                        data.save(pr, &record)?;
                        return Err("ledger open or anchor publish failed".into());
                    }
                    match effect {
                        Ok(succeeded) => {
                            record.succeeded.extend(succeeded);
                        }
                        // A pause the effect read is no failure: the next
                        // decision reads it.
                        Err((_, error)) if error.is::<super::pause::Paused>() => {
                            report.error = Some(error.to_string());
                        }
                        // What stopped reading before the permission was
                        // used is degraded: recorded, and the decision
                        // saved waits on it, naming it.
                        Err((kind, error)) => {
                            // A stop request has its own persisted attempt
                            // deadline; PR backoff would starve other runs. A
                            // read that failed before permission was used
                            // (`Withdrawn`) is degraded, not a failed effect:
                            // its error books the pass again without putting
                            // the PR into retry backoff. Nor does a seated
                            // PR's own wait that failed for what says nothing
                            // of it (`degraded::passes`): a retry would take
                            // it out of the train, and hold no one's landing
                            // but its own (Conary#678). Its next pass decides
                            // on what it reads then, and writes what wasn't
                            // written; the queue's backoff on its error
                            // bounds how soon.
                            let kept = facts.train.seat.is_some()
                                && matches!(next.step, Step::Wait { .. })
                                && super::degraded::passes(&*error);
                            if !error.is::<super::degraded::Withdrawn>()
                                && !kept
                                && !(matches!(next.step, Step::CancelDeferred(_))
                                    && kind == Failure::Deferred
                                    && error.downcast_ref::<crate::ApiError>().is_some())
                            {
                                record.failed = Some(kind);
                                record.failed_why = Some(error.to_string());
                            }
                            report.error = Some(error.to_string());
                            if let Some(withdrawn) =
                                error.downcast_ref::<super::degraded::Withdrawn>()
                            {
                                if let Err(e) = access.record_degraded(
                                    repo,
                                    pr,
                                    &withdrawn.0,
                                    |_| false,
                                    Some(&mut observed_last),
                                )? {
                                    report.error =
                                        Some(format!("{error}; recording it failed: {e}"));
                                }
                                super::degraded::wait(&mut next, &withdrawn.0);
                                for d in &withdrawn.0 {
                                    if !next.degraded.iter().any(|n| n.what == d.what) {
                                        next.degraded.push(d.clone());
                                    }
                                }
                            }
                        }
                    }
                    super::recover::answered(&mut next, &record.memory);
                    data.save(pr, &record)?;
                }
                next.wait_until = next
                    .wait_until
                    .into_iter()
                    .chain(
                        record
                            .jobs
                            .iter()
                            .filter(|w| !w.posted)
                            .map(super::jobs::wake_deadline)
                            .filter(|&deadline| deadline > self.now),
                    )
                    .chain(super::deferred::deadline(
                        &facts,
                        &record.dispatches,
                        self.now,
                    ))
                    .min();
                report.next = Some(next.clone());
                record.decision = Some(next.clone());
                if let Some(data) = &data {
                    data.save(pr, &record)?;
                    data.record_pass_at(pr, self.now)?;
                }
                occupancy.observed(self.root, &facts, &next, self.now, self.dry_run)?;
                if stepping && report.error.is_none() && grants(&next, &facts) {
                    decided.granted.push(super::train::Granted {
                        facts,
                        step: next.step,
                    });
                }
                Ok(())
            })();
            // What the PR's effect met stops the pass before the next PR.
            halt(github)?;
            if let Some(err) = access.take_fatal() {
                return Err(err);
            }
            if let Err(error) = result {
                report.error = Some(error.to_string());
            }
            reports.push(report);
        }
        // A grant held over for a PR whose decision didn't come (its read
        // failed, it errored, it's no longer open) is withdrawn before the
        // train steps: no grant outlives a pass that didn't read it again.
        if let Some(data) = &data {
            for pr in held_over {
                let withdrawn = data.load(pr).and_then(|mut record| {
                    super::ledger::withdraw_live(pr, data, &mut record)?;
                    super::ledger::cleanup(
                        github,
                        repo,
                        pr,
                        data,
                        &mut record,
                        &self.config.settings.flow_authors,
                    )
                });
                if let Err(e) = withdrawn {
                    let said = format!("withdrawing its grant: {e}");
                    match reports.iter_mut().find(|r| r.pr == pr) {
                        Some(report) => {
                            report.error = Some(match report.error.take() {
                                Some(was) => format!("{was}; {said}"),
                                None => said,
                            })
                        }
                        None => recovery.push((pr, said)),
                    }
                }
            }
            halt(github)?;
        }
        for (pr, error) in recovery {
            if !reports.iter().any(|r| r.pr == pr) {
                reports.push(Report {
                    repo: repo.clone(),
                    pr,
                    next: None,
                    error: Some(error),
                    owner_approval: None,
                    revision: None,
                });
            }
        }
        // Once every open PR was seen to, the train steps, still under the
        // repository's lock.
        if stepping && let Some(data) = &data {
            access.step_train(self, github, repo, data, &decided, &mut reports)?;
        }
        reports.sort_by_key(|r| r.pr);
        Ok(reports)
    }
    /// The decision for a PR a read it can't go on without failed for: it
    /// waits at no stage, naming the read, and nothing acts for it. What
    /// its reads met (that read first) is recorded, and what they answered
    /// is cleared. Its error books the pass again, to read it again.
    #[allow(clippy::too_many_arguments)]
    fn stopped(
        &self,
        access: &mut LedgerAccess<'_>,
        data: Option<&Data>,
        pull: &crate::api::PullRequest,
        record: &mut Record,
        report: &mut Report,
        (found, answered): (
            Vec<super::Degradation>,
            &std::collections::BTreeSet<super::Degraded>,
        ),
        error: &dyn std::error::Error,
        observed_last: Option<&mut Option<Option<conary_core::OpId>>>,
    ) -> Result<()> {
        let again = |w: &super::Degraded| answered.contains(w);
        let recorded = if !self.dry_run {
            access.record_degraded(&report.repo, pull.number, &found, again, observed_last)?
        } else {
            Ok(())
        };
        let next = access.with_ledger(false, |ledger| {
            super::degraded::waiting(
                &found,
                again,
                super::Rank::of(&self.config.settings, &self.config.trusted_authors, pull).level,
                if recorded.is_ok() { ledger } else { None },
                &report.repo,
                pull.number,
            )
        })?;
        report.revision = Some(Revision::from(pull));
        report.error = Some(match &recorded {
            Ok(()) => format!("{}; {error}", next.description),
            Err(r) => format!("{}; {error}; recording it failed: {r}", next.description),
        });
        record.decision = Some(next.clone());
        report.next = Some(next);
        if let Some(data) = data {
            data.save(pull.number, record)?;
        }
        Ok(())
    }
    pub(crate) fn path(&self, kind: &str) -> Option<&Path> {
        match kind {
            "fix" => self.config.plugins.fix.as_deref(),
            "judge" => self.config.plugins.judge.as_deref(),
            "proof" => self.config.plugins.proof.as_deref(),
            "job" => self.config.plugins.job.as_deref(),
            _ => None,
        }
    }
}
/// The id the next job [`Pass::start`] starts on the PR gets.
pub(super) fn job_id(facts: &Facts, record: &Record) -> Result<String> {
    let sequence = record
        .sequence
        .checked_add(1)
        .ok_or("job sequence exhausted")?;
    Ok(format!("{}-{sequence}", facts.number))
}
pub(super) fn plugin_kind(step: &Step) -> Option<&'static str> {
    match step {
        Step::HandFix(_) => Some("fix"),
        Step::Judge(_) => Some("judge"),
        Step::Prepare | Step::Prove => Some("proof"),
        Step::Stuck(..) => Some("job"),
        _ => None,
    }
}

/// Whether `f`'s read shows its train's stage label and none of the flow's
/// other stage labels: what a renewed seat writes when it doesn't.
fn labelled(f: &Facts) -> bool {
    let labels = &f.settings.stage_labels;
    let train = labels.label(Stage::Train);
    train.is_none_or(|t| f.labels.iter().any(|l| l.eq_ignore_ascii_case(t)))
        && f.labels
            .iter()
            .filter(|l| labels.owns(l))
            .all(|l| train.is_some_and(|t| l.eq_ignore_ascii_case(t)))
}

/// Whether `record`'s live grant is a seat's in its train under the
/// current `settled_context`: its last decision was the wait a seated PR is
/// granted ([`grants`]).
fn seat_granted(record: &Record, settled_context: &str) -> bool {
    !record.live.is_empty()
        && record.live.iter().all(|g| g.context == settled_context)
        && record
            .decision
            .as_ref()
            .is_some_and(|d| d.stage == Stage::Train && matches!(d.step, Step::Wait { .. }))
}

/// Whether `next`, decided on this pass's read of `f`, gives the seat's
/// grant `record` holds again with unchanged state: the same head, the same
/// wait in its train, granted under `f.settings.settled_context`, and still
/// `success` by one of the flow's own authors on GitHub (`f.settled_state`).
/// Description changes alone never trigger a withdraw/republish cycle (Conary#689).
fn renews(record: &Record, f: &Facts, next: &Next) -> bool {
    record.live.len() == 1
        && record
            .live
            .contains(&Grant::new(&f.revision.head, &f.settings.settled_context))
        && !record.is_settlement_capped(&f.revision.head)
        && grants(next, f)
        && next.stage == Stage::Train
        && matches!(next.step, Step::Wait { .. })
        && f.settled_state.as_deref() == Some("success")
        && record
            .decision
            .as_ref()
            .is_some_and(|d| d.stage == Stage::Train && matches!(d.step, Step::Wait { .. }))
}

/// Stops a pass that met GitHub's rate limit, failing it with that limit:
/// every call after it fails unasked, so nothing after it is read, and
/// nothing is decided, granted or stepped on what the limit kept back. What
/// the pass did before it stands; its reports are dropped, and the mailbox
/// books its repository's retry from the limit.
fn halt<G: super::Read + ?Sized>(github: &G) -> Result<()> {
    match github.limited() {
        Some(limit) => Err(limit.into()),
        None => Ok(()),
    }
}

pub(crate) fn grants(next: &Next, f: &Facts) -> bool {
    matches!(next.step, Step::Merge | Step::JoinTrain)
        || next.stage == Stage::Train
            && matches!(next.step, Step::Wait { .. })
            && f.train.seat.is_some()
}
