//! On-demand ledger access for flow passes: lock-free reads via [`conary_core::Kept`]
//! snapshots and short-lived anchored write critical sections opened only when
//! the pass actually mutates the ledger.
use super::super::persist::{Error, Result};
use super::super::{Degradation, Degraded, Facts, Write};
use super::Report;
use conary_core::op::Repo;
use conary_core::policy::Classified;
use conary_core::{Kept, Ledger, OpId, Policy, Store};
use ed25519_dalek::VerifyingKey;
use std::collections::BTreeSet;

pub(crate) type WriteHook<'a> = &'a mut dyn FnMut(&mut dyn FnMut(&mut Store)) -> Result<()>;

pub(in crate::flow) enum LedgerAccess<'a> {
    /// Caller-managed store (`Pass::run`): `store` is already open (or absent
    /// for dry runs / read-only passes using `read`).
    Direct {
        store: Option<&'a mut Store>,
        read: Option<&'a Ledger>,
    },
    /// On-demand anchored access (`events::Runtime`): lock-free reads against a
    /// [`Kept`] snapshot and short-lived `open_anchored` + publish critical
    /// sections only when mutating the ledger.
    OnDemand {
        kept: &'a Kept,
        public: &'a VerifyingKey,
        write: Option<WriteHook<'a>>,
        /// Fatal ledger/anchor error from opening or publishing, surfaced to
        /// abort the pass rather than recorded as a per-PR error.
        fatal: Option<Error>,
    },
}

impl<'a> LedgerAccess<'a> {
    pub(in crate::flow) fn can_write(&self) -> bool {
        match self {
            Self::Direct { store, .. } => store.is_some(),
            Self::OnDemand { write, .. } => write.is_some(),
        }
    }

    pub(in crate::flow) fn has_ledger(&self) -> bool {
        match self {
            Self::Direct { store, read } => store.is_some() || read.is_some(),
            Self::OnDemand { .. } => true,
        }
    }

    pub(in crate::flow) fn is_on_demand(&self) -> bool {
        matches!(self, Self::OnDemand { .. })
    }

    pub(in crate::flow) fn has_fatal(&self) -> bool {
        matches!(self, Self::OnDemand { fatal: Some(_), .. })
    }

    pub(in crate::flow) fn take_fatal(&mut self) -> Option<Error> {
        match self {
            Self::Direct { .. } => None,
            Self::OnDemand { fatal, .. } => fatal.take(),
        }
    }

    pub(in crate::flow) fn direct_store(&mut self) -> Option<&mut Option<&'a mut Store>> {
        match self {
            Self::Direct { store, .. } => Some(store),
            Self::OnDemand { .. } => None,
        }
    }

    /// Reads the ledger without taking the writer lock in `OnDemand` mode.
    /// In `Direct` mode, refreshes the open store when `refresh` is set.
    pub(in crate::flow) fn with_ledger<R>(
        &mut self,
        refresh: bool,
        f: impl FnOnce(Option<&Ledger>) -> R,
    ) -> Result<R> {
        match self {
            Self::Direct { store, read } => {
                let ledger = match store.as_deref_mut() {
                    Some(store) if refresh => Some(store.refresh()?),
                    Some(store) => Some(store.ledger()),
                    None => *read,
                };
                Ok(f(ledger))
            }
            Self::OnDemand { kept, public, .. } => {
                let lease = kept.read(public)?;
                Ok(f(Some(&*lease)))
            }
        }
    }

    /// Runs `f` against a writable [`Store`], opening, publishing, and
    /// releasing the anchored store around the call in `OnDemand` mode.
    pub(in crate::flow) fn write<T>(
        &mut self,
        f: impl FnOnce(&mut Store) -> T,
    ) -> Result<Option<T>> {
        match self {
            Self::Direct { store, .. } => Ok(store.as_deref_mut().map(f)),
            Self::OnDemand { write, fatal, .. } => {
                let Some(with_writer) = write.as_deref_mut() else {
                    return Ok(None);
                };
                let mut f = Some(f);
                let mut out = None;
                let res = with_writer(&mut |store| {
                    if let Some(f) = f.take() {
                        out = Some(f(store));
                    }
                });
                if let Err(err) = res {
                    *fatal = Some(err);
                    return Err("ledger open or anchor publish failed".into());
                }
                Ok(out)
            }
        }
    }

    /// Appends or clears degraded paths for `(repo, pr)` only when the ledger
    /// actually needs a write, updating `observed_last` in `OnDemand` mode.
    pub(super) fn record_degraded(
        &mut self,
        repo: &Repo,
        pr: u64,
        seen: &[Degradation],
        ran: impl Fn(&Degraded) -> bool,
        observed_last: Option<&mut Option<Option<OpId>>>,
    ) -> Result<Result<()>> {
        if !self.can_write() {
            return Ok(Ok(()));
        }
        let needs = self.with_ledger(false, |ledger| {
            degraded_needs_write(ledger, repo, pr, seen, &ran)
        })?;
        if !needs {
            return Ok(Ok(()));
        }
        let Some(outcome) = self.write(|store| -> Result<_> {
            super::super::degraded::record(store, repo, pr, seen, &ran)?;
            Ok(store
                .ledger()
                .by_pr(repo, pr)
                .and_then(conary_core::ledger::Change::last))
        })?
        else {
            return Ok(Ok(()));
        };
        match outcome {
            Ok(last) => {
                if self.is_on_demand()
                    && let Some(slot) = observed_last
                {
                    *slot = Some(last);
                }
                Ok(Ok(()))
            }
            Err(e) => Ok(Err(e)),
        }
    }

    /// Classifies `facts` against the ledger, reusing the lock-free snapshot
    /// in `OnDemand` mode when the PR's open revision, intent, policy, and
    /// raises are already recorded. Returns the PR's observed last op id when
    /// tracking concurrent writes in `OnDemand` mode.
    pub(super) fn classify<G: Write>(
        &mut self,
        pass: &super::Pass<'_>,
        github: &G,
        facts: &mut Facts,
        record: &mut super::super::Record,
    ) -> Result<Option<Option<OpId>>> {
        if !self.can_write() {
            return Ok(None);
        }
        if self.is_on_demand()
            && let Some((said, last)) =
                already_classified(self, github, pass.policy, facts, &record.memory.raised)?
        {
            if !super::super::read::excluded(facts) {
                facts.classified = said;
            }
            return Ok(Some(last));
        }
        let last = self
            .write(|store| -> Result<_> {
                super::super::ledger::classify(pass, github, facts, record, store)?;
                Ok(store
                    .ledger()
                    .by_pr(&facts.repo, facts.number)
                    .and_then(conary_core::ledger::Change::last))
            })?
            .expect("checked can_write above")?;
        Ok(self.is_on_demand().then_some(last))
    }

    /// Reconciles pending landing intents for `(repo, pr)` under a writable
    /// store when any exist.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn reconcile<G: Write>(
        &mut self,
        settings: &super::super::Settings,
        github: &G,
        repo: &Repo,
        data: &super::super::Data,
        pr: u64,
        record: &mut super::super::Record,
    ) -> Result<Result<()>> {
        if record.landing.is_none() && record.pending.is_empty() {
            return Ok(Ok(()));
        }
        if !self.can_write() {
            return Ok(Err("pending landing needs an anchored ledger".into()));
        }
        Ok(self
            .write(|store| {
                super::super::ledger::reconcile(settings, github, repo, data, store, pr, record)
            })?
            .expect("checked can_write above"))
    }

    /// Steps the repository's train when active work exists, checking the
    /// lock-free snapshot first in `OnDemand` mode so an idle or paused train
    /// never takes the writer lock.
    pub(super) fn step_train<G: Write>(
        &mut self,
        pass: &super::Pass<'_>,
        github: &G,
        repo: &Repo,
        data: &super::super::Data,
        decided: &super::super::train::Decided,
        reports: &mut [Report],
    ) -> Result<()> {
        if !self.can_write() {
            return Ok(());
        }
        if self.is_on_demand() {
            let active = self.with_ledger(false, |ledger| {
                ledger.is_some_and(|l| train_needs_step(l, repo, &decided.out, reports))
            })?;
            if !active || matches!(super::super::pause::read(pass.root, repo), Ok(Some(_))) {
                return Ok(());
            }
        }
        self.write(|store| {
            super::super::train::step(pass, github, repo, data, decided, store, reports)
        })?
        .expect("checked can_write above")?;
        super::halt(github)
    }
}

/// Whether `degraded::record` would actually append a `Degraded` or `Restored`
/// op for `(repo, pr)` against `ledger`.
pub(super) fn degraded_needs_write(
    ledger: Option<&Ledger>,
    repo: &Repo,
    pr: u64,
    seen: &[Degradation],
    ran: impl Fn(&Degraded) -> bool,
) -> bool {
    let Some(change) = ledger.and_then(|l| l.by_pr(repo, pr)) else {
        return false;
    };
    let Some(revision) = change.current else {
        return false;
    };
    let active: Vec<&Degraded> = change.degraded(revision).map(|d| &d.what).collect();
    seen.iter().any(|d| !active.contains(&&d.what))
        || active
            .iter()
            .any(|what| ran(what) && !seen.iter().any(|d| &d.what == *what))
}

/// Checks whether the lock-free ledger snapshot already holds `f`'s current
/// open revision, intent, and classification under `policy` and `raised`, so a
/// read-only pass does not acquire the ledger writer lock.
pub(super) fn already_classified<G: Write>(
    access: &mut LedgerAccess<'_>,
    github: &G,
    policy: &Policy,
    f: &Facts,
    raised: &BTreeSet<String>,
) -> Result<Option<(Classified, Option<OpId>)>> {
    if !f.open {
        return Ok(None);
    }
    let Some(base_tip) = f.base_tip.as_deref() else {
        return Ok(None);
    };
    let candidate = access.with_ledger(false, |ledger| {
        let c = ledger?.by_pr(&f.repo, f.number)?;
        if c.status() != conary_core::ledger::Status::Open {
            return None;
        }
        if !c
            .intent
            .as_ref()
            .is_some_and(|i| i.summary == f.title && i.body == f.description)
        {
            return None;
        }
        let rev_id = c.current?;
        let rev = c.revision(rev_id)?;
        if rev.head.as_str() != f.revision.head {
            return None;
        }
        let all_raised =
            conary_core::policy::raises(c.raised().iter().chain(raised).map(String::as_str));
        let classed = c.class_of(rev_id)?;
        if classed.policy != policy.digest() || classed.raised != all_raised {
            return None;
        }
        Some((
            rev.base.to_string(),
            Classified {
                class: classed.class,
                because: classed.because.clone(),
                docs: classed.docs,
                raised: classed.raised.clone(),
            },
            c.last(),
        ))
    })?;
    let Some((rev_base, said, last)) = candidate else {
        return Ok(None);
    };
    // Verify merge-base outside any `Kept` lease when the base branch moved.
    if rev_base != base_tip {
        let base = github.merge_base(&f.repo.to_string(), base_tip, &f.revision.head)?;
        if base != rev_base {
            return Ok(None);
        }
    }
    Ok(Some((said, last)))
}

/// Whether `flow::train::step` has active work to step for `repo` (matching
/// `flow/train.rs::held`'s early returns) so an idle train never opens the
/// ledger writer lock.
pub(super) fn train_needs_step(
    ledger: &Ledger,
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
            .is_some_and(|c| matches!(c.state, conary_core::ledger::State::Finished { .. }))
    });
    if train.joined().is_empty()
        && train.in_flight().is_none()
        && finished
        && ledger.red_alone(repo).is_empty()
    {
        return false;
    }
    let unseen =
        |pr: u64| !out.contains(&pr) && reports.iter().any(|r| r.pr == pr && r.error.is_some());
    !train
        .joined()
        .iter()
        .filter_map(|m| ledger.change(m.change).map(|c| c.pr))
        .any(unseen)
}
