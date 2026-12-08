//! Checks too heavy to run on every push. A repository's machine
//! configuration names them; they start only once review is ready, and
//! landing needs their successful evidence. Nothing here is on by default.
//!
//! Review readiness and landing permission are different questions. Starting
//! the work asks only the first (a clean review with its threads resolved, or
//! no reviewer configured); the `review-settled` permission asks the second,
//! so waiting for the work's evidence can never be what blocks its start.
use super::decide::{Decision, at, wait};
use super::persist::Result;
use super::*;
use crate::api::ApiError;
use crate::attest::Actions;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// How one deferred check is started: a `workflow_dispatch` workflow of the
/// repository, run from `ref` (the default branch if omitted). The workflow
/// gets the inputs `pr`, `head`, `base`, `check` and `dispatch_id`; see
/// burrow's docs/CANON.md for what it must do with them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Start {
    /// The workflow file (or id) dispatched to run the check.
    #[schemars(extend("x-spender" = false))]
    pub workflow: String,
    /// The ref the workflow is dispatched on; the default branch if unset.
    #[serde(rename = "ref", default)]
    #[schemars(extend("x-spender" = false))]
    pub git_ref: Option<String>,
}

/// Machine-owned. No checks means off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DeferredConfig {
    /// The deferred checks, by check name: the workflow each is dispatched
    /// through once review is ready. None, the default, defers nothing.
    #[schemars(extend("x-spender" = true))]
    pub checks: BTreeMap<String, Start>,
    /// Seconds a dispatch may stay unseen (or a finished run without its
    /// evidence) before it counts as lost and may be sent again.
    #[schemars(extend("x-spender" = false))]
    pub start_timeout: u64,
    /// Seconds a started run may take before it is cancelled and lost.
    #[schemars(extend("x-spender" = false))]
    pub run_timeout: u64,
    /// Dispatches per check and head before giving up.
    #[schemars(extend("x-spender" = false))]
    pub attempts: u32,
}

impl Default for DeferredConfig {
    fn default() -> Self {
        Self {
            checks: BTreeMap::new(),
            start_timeout: 900,
            run_timeout: 21600,
            attempts: 3,
        }
    }
}

impl DeferredConfig {
    pub fn validate(&self, settings: &Settings, negative: Option<&str>) -> Result<()> {
        for (name, start) in &self.checks {
            if name.trim().is_empty() || start.workflow.trim().is_empty() {
                return Err("a deferred check needs a name and a workflow".into());
            }
            if start.workflow.contains(['/', '?', '#', ' ']) {
                return Err(format!(
                    "deferred workflow {:?} must be a file name or id",
                    start.workflow
                )
                .into());
            }
            if start
                .git_ref
                .as_deref()
                .is_some_and(|r| r.trim().is_empty())
            {
                return Err("a deferred check's ref cannot be empty".into());
            }
            if settings.proofs.keys().any(|p| p.eq_ignore_ascii_case(name))
                || negative == Some(name.as_str())
                || name.to_lowercase().starts_with("conary/")
                || name.eq_ignore_ascii_case(&settings.settled_context)
            {
                return Err(format!("deferred check {name:?} collides with another gate").into());
            }
        }
        // The train's gate asks its candidate only for `evidence.require`,
        // attested on the tree that lands; a deferred check proves the PR's
        // head alone, so on a train it would never run on the landing tree.
        if !self.checks.is_empty() && settings.train {
            return Err("deferred checks cannot be used with the train: \
                        they never run on the candidate tree that lands"
                .into());
        }
        if !self.checks.is_empty() && (self.attempts == 0 || self.start_timeout == 0) {
            return Err("deferred attempts and start_timeout must be above zero".into());
        }
        Ok(())
    }
}

/// Seconds between asking again to stop a run that is still going.
const RETRY: u64 = 60;

/// A dispatch Conary owns, saved before it is sent so that an uncertain
/// response is never answered by sending it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dispatch {
    pub check: String,
    /// The workflow it was sent to, kept so that changing the configuration
    /// never loses a run that is still going.
    pub workflow: String,
    /// The ref it was sent to, resolved: the configured one or the default
    /// branch then. A different ref is different work.
    pub git_ref: String,
    pub head: String,
    /// Unique to this dispatch. The run is titled with it and the signed
    /// evidence of the job names it.
    pub dispatch_id: String,
    pub sent_at: u64,
    /// The workflow run, once seen.
    pub run: Option<u64>,
    /// When GitHub last accepted a request to stop it. A request is not a
    /// stop: the dispatch is kept until its run is seen finished.
    pub cancel_asked: Option<u64>,
    /// Saved before every stop request, even when its response fails.
    /// Retry ordering and deadlines belong to each dispatch.
    #[serde(default)]
    pub cancel_attempted: Option<u64>,
    /// Asked to stop by a pause or a hold, not lost: once its run is seen
    /// stopped it is forgotten, so the check starts afresh once lifted and
    /// the stop spends none of its attempts. A run that passed anyway stays.
    #[serde(default)]
    pub vacated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deferral {
    /// Nothing live is owned for this head: start it.
    Unstarted,
    /// Owned and neither lost nor finished; look again at `wake`.
    InFlight { wake: u64 },
    /// Earlier work of this check (an old head, a lost run) may still be
    /// running: nothing replaces it until it is seen stopped.
    Stopping { wake: u64 },
    /// A successful check run of the owned run's own job. `run` and
    /// `check_run` are the one record that must also carry the attestation.
    Done { run: u64, check_run: u64 },
    /// An owned current-head run failed and needs branch repair.
    Failed,
    /// Lost too many times for this head.
    Exhausted,
}

/// The evidence a deferred check offers: one owned dispatch and the check run
/// of its own job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Proof {
    pub name: String,
    pub dispatch_id: String,
    pub run: u64,
    /// The commit the run is on, which hosts its job's check run.
    pub sha: String,
    pub check_run: u64,
}

/// The failing owned producer, kept separately from ordinary commit CI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredFailure {
    pub run: u64,
    pub check_run: Option<u64>,
    pub conclusion: String,
}

/// What reading GitHub says about the dispatches in a record.
#[derive(Debug, Default)]
pub(super) struct Observation {
    pub deferrals: BTreeMap<String, Deferral>,
    /// Dispatch ids of runs to stop: obsolete heads, lost or vacated, and still
    /// running.
    pub stale: Vec<String>,
    /// Dispatch ids of current runs still going and never asked to stop: what a
    /// pause or a hold asks to stop.
    pub running: Vec<String>,
    /// The earliest moment a dispatch needs another look, whatever else the
    /// pass decides, from the same observed state that decides loss.
    pub wake: Option<u64>,
    /// The record behind each `Done`.
    pub proofs: BTreeMap<String, Proof>,
    pub failures: BTreeMap<String, DeferredFailure>,
    adopt: Vec<(String, u64)>,
    retire: BTreeSet<String>,
}

impl Observation {
    /// Save what was learned. Never done in a dry run.
    pub(super) fn apply(&self, record: &mut Record) -> bool {
        let before = record.dispatches.clone();
        for d in &mut record.dispatches {
            if let Some((_, run)) = self.adopt.iter().find(|(n, _)| *n == d.dispatch_id) {
                d.run = Some(*run);
            }
        }
        record
            .dispatches
            .retain(|d| !self.retire.contains(&d.dispatch_id));
        record.dispatches != before
    }
}

fn titled(run: &crate::api::WorkflowRun, dispatch_id: &str) -> bool {
    run.display_title
        .as_deref()
        .is_some_and(|t| t.split_whitespace().any(|w| w == dispatch_id))
}

fn lapses(d: &Dispatch, run: Option<&crate::api::WorkflowRun>, c: &DeferredConfig) -> u64 {
    match run {
        Some(r) if r.status != "completed" => d.sent_at.saturating_add(c.run_timeout),
        // Retryable terminal outcomes and missing/invalid evidence have the
        // same eligibility boundary as begin, even when they finish early.
        _ => d.sent_at.saturating_add(c.start_timeout),
    }
}

fn stop_due(d: &Dispatch) -> Option<u64> {
    d.cancel_attempted
        .or(d.cancel_asked)
        .map(|t| t.saturating_add(RETRY))
}

pub(super) fn next_stop_check(record: &Record, config: &DeferredConfig, now: u64) -> Option<u64> {
    record
        .dispatches
        .iter()
        .filter(|d| !d.vacated && d.cancel_asked.is_none())
        .map(|d| {
            stop_due(d)
                .unwrap_or_else(|| {
                    d.sent_at
                        .saturating_add(config.start_timeout)
                        .min(now.saturating_add(60))
                })
                .max(now.saturating_add(1))
        })
        .min()
}

fn failed(run: &crate::api::WorkflowRun) -> bool {
    run.status == "completed"
        && matches!(
            run.conclusion.as_deref(),
            Some("failure" | "timed_out" | "action_required")
        )
}

/// Each dispatch's run, by dispatch id: none while it hasn't been seen. A saved run
/// is read by its id; one not yet seen is looked for in its own workflow's
/// listing from when the earliest such dispatch was sent.
fn runs<G: Read + ?Sized>(
    github: &G,
    repo: &str,
    dispatches: &[Dispatch],
) -> std::result::Result<BTreeMap<String, Option<crate::api::WorkflowRun>>, ApiError> {
    let mut listed: BTreeMap<&str, Vec<crate::api::WorkflowRun>> = BTreeMap::new();
    for d in dispatches.iter().filter(|d| d.run.is_none()) {
        if !listed.contains_key(d.workflow.as_str()) {
            let since = dispatches
                .iter()
                .filter(|o| o.run.is_none() && o.workflow == d.workflow)
                .map(|o| o.sent_at)
                .min()
                .unwrap_or(d.sent_at)
                .saturating_sub(300);
            listed.insert(&d.workflow, github.workflow_runs(repo, &d.workflow, since)?);
        }
    }
    let mut run_of = BTreeMap::new();
    for d in dispatches {
        let run = match d.run {
            Some(id) => github.dispatched_run(repo, id)?,
            None => listed
                .get(d.workflow.as_str())
                .and_then(|l| l.iter().find(|r| titled(r, &d.dispatch_id)))
                .cloned(),
        };
        run_of.insert(d.dispatch_id.clone(), run);
    }
    Ok(run_of)
}

/// Populate the same deferred observations for a pass and its scope rereads.
pub(super) fn hydrate<G: Write>(
    github: &G,
    f: &mut Facts,
    evidence: Option<&Evidence>,
    now: u64,
) -> Result<Observation> {
    // Who may attest, read once: a trust that doesn't load is the pass's
    // error, never a rejected proof that would spend an attempt. Only CI's
    // attestation proves a deferred check, so the producer keys, read or
    // not, have no say here.
    let trust = match evidence {
        Some(e) if !f.settings.deferred.checks.is_empty() => Some(e.ci_trust()?),
        _ => None,
    };
    let seen = observe(github, f, now, &|p| match &trust {
        Some(trust) => super::evidence::deferred(github, f, trust, p).map(|r| r.is_ok()),
        None => Ok(false),
    })?;
    f.deferred.clone_from(&seen.deferrals);
    f.deferred_failures.clone_from(&seen.failures);
    f.deferred_stale.clone_from(&seen.stale);
    f.deferred_running.clone_from(&seen.running);
    f.deferred_wake = seen.wake;
    Ok(seen)
}

/// Read the dispatches and their evidence. Evidence is a completed, successful
/// check run that is the job of the owned dispatch's own workflow run, on the
/// commit the run is on (a dispatch's is its ref's tip, never the PR's head),
/// that `prove` also accepts as attested for this head, tree and dispatch id. The
/// name alone is nothing, a missing run is never a pass, and a candidate
/// `prove` refuses leaves the dispatch subject to loss and retry.
pub(super) fn observe<G: Read + Actions + ?Sized>(
    github: &G,
    f: &Facts,
    now: u64,
    prove: &dyn Fn(&Proof) -> std::result::Result<bool, ApiError>,
) -> std::result::Result<Observation, crate::api::ApiError> {
    let config = &f.settings.deferred;
    let mut seen = Observation::default();
    if config.checks.is_empty() && f.dispatches.is_empty() {
        return Ok(seen);
    }
    let repo = f.repo.to_string();
    let run_of = runs(github, &repo, &f.dispatches)?;
    let obsolete = |d: &Dispatch| {
        d.head != f.revision.head
            || config.checks.get(&d.check).is_none_or(|s| {
                s.workflow != d.workflow
                    || s.git_ref.as_deref().unwrap_or(&f.default_branch) != d.git_ref
            })
    };
    let mut unsettled = Vec::new();
    let mut asks: Vec<(Option<u64>, String)> = Vec::new();
    for d in &f.dispatches {
        let run = run_of[d.dispatch_id.as_str()].as_ref();
        if d.run.is_none()
            && let Some(r) = run
        {
            seen.adopt.push((d.dispatch_id.clone(), r.id));
        }
        let lost = now >= lapses(d, run, config);
        let live = run.is_some_and(|r| r.status != "completed");
        // A complete dispatch id listing without a match cannot prove that an
        // accepted dispatch will never appear. Only a terminal run or an
        // authoritative lookup of a previously adopted ID settles ownership.
        let settled = !live && (run.is_some() || d.run.is_some());
        let passed = run.is_some_and(|r| r.conclusion.as_deref() == Some("success"));
        if live && (obsolete(d) || lost || d.vacated) && stop_due(d).is_none_or(|t| now >= t) {
            asks.push((d.cancel_attempted.or(d.cancel_asked), d.dispatch_id.clone()));
        }
        if live && !(obsolete(d) || lost || d.vacated) {
            seen.running.push(d.dispatch_id.clone());
        }
        // Unknown obsolete work remains discoverable until its disposition is
        // known. A vacated run is forgotten once stopped, unless it passed.
        if settled && (obsolete(d) || d.vacated && !passed) {
            seen.retire.insert(d.dispatch_id.clone());
        } else if !settled && (obsolete(d) || live && (lost || d.vacated)) {
            unsettled.push(d);
        }
    }
    // Never-asked runs first, then the longest since asked: an ignored
    // request never starves another run's first.
    asks.sort();
    seen.stale = asks.into_iter().map(|(_, n)| n).collect();
    let here: Vec<&Dispatch> = f
        .dispatches
        .iter()
        .filter(|d| !obsolete(d) && !seen.retire.contains(&d.dispatch_id))
        .collect();
    for name in config.checks.keys() {
        let owned: Vec<&&Dispatch> = here.iter().filter(|d| &d.check == name).collect();
        let mut proof = None;
        let mut failure = None;
        for d in &owned {
            let Some(run) = run_of[d.dispatch_id.as_str()].as_ref() else {
                continue;
            };
            if failed(run) {
                let mut check_run = None;
                for c in github
                    .check_runs(&repo, &run.head_sha)?
                    .iter()
                    .filter(|c| &c.name == name)
                {
                    if github.job(&repo, c.id)?.is_some_and(|j| j.run_id == run.id) {
                        check_run = Some(c.id);
                    }
                }
                failure = Some(DeferredFailure {
                    run: run.id,
                    check_run,
                    conclusion: run.conclusion.clone().expect("failed conclusion"),
                });
                continue;
            }
            if run.status != "completed" || run.conclusion.as_deref() != Some("success") {
                continue;
            }
            for c in github.check_runs(&repo, &run.head_sha)?.iter().filter(|c| {
                &c.name == name
                    && c.status == "completed"
                    && c.conclusion.as_deref() == Some("success")
            }) {
                if github.job(&repo, c.id)?.is_some_and(|j| j.run_id == run.id) {
                    let candidate = Proof {
                        name: name.clone(),
                        dispatch_id: d.dispatch_id.clone(),
                        run: run.id,
                        sha: run.head_sha.clone(),
                        check_run: c.id,
                    };
                    if prove(&candidate)? {
                        proof = Some(candidate);
                    }
                }
            }
        }
        let stopping: Vec<u64> = unsettled
            .iter()
            .filter(|d| &d.check == name)
            .map(|d| {
                stop_due(d)
                    .unwrap_or_else(|| now.saturating_add(RETRY))
                    .max(now.saturating_add(1))
            })
            .collect();
        if proof.is_none()
            && let Some(failure) = failure
        {
            seen.failures.insert(name.clone(), failure);
        }
        let state = if let Some(wake) = stopping.into_iter().min() {
            Deferral::Stopping { wake }
        } else if let Some(done) = proof {
            let state = Deferral::Done {
                run: done.run,
                check_run: done.check_run,
            };
            seen.proofs.insert(name.clone(), done);
            state
        } else if seen.failures.contains_key(name) {
            Deferral::Failed
        } else {
            let wakes: Vec<u64> = owned
                .iter()
                .map(|d| lapses(d, run_of[d.dispatch_id.as_str()].as_ref(), config))
                .filter(|t| now < *t)
                .collect();
            match wakes.into_iter().min() {
                Some(wake) => Deferral::InFlight { wake },
                None if owned.len() >= config.attempts as usize => Deferral::Exhausted,
                None => Deferral::Unstarted,
            }
        };
        seen.deferrals.insert(name.clone(), state);
    }
    // Removing a configured gate does not remove ownership of uncertain work.
    // Keep that cleanup in the landing gate too, until it is settled.
    for d in &unsettled {
        seen.deferrals
            .entry(d.check.clone())
            .or_insert_with(|| Deferral::Stopping {
                wake: stop_due(d)
                    .unwrap_or(now.saturating_add(RETRY))
                    .max(now.saturating_add(1)),
            });
    }
    // Booked from the same states: unseen, running, finished awaiting its
    // evidence, and stopping, whatever the pass then decides.
    let proven = |d: &Dispatch| {
        seen.deferrals.values().any(|s| {
            matches!(s, Deferral::Done { run, .. }
                if Some(*run) == run_of[d.dispatch_id.as_str()].as_ref().map(|r| r.id))
        })
    };
    seen.wake = f
        .dispatches
        .iter()
        .filter(|d| !seen.retire.contains(&d.dispatch_id) && !proven(d))
        .filter_map(|d| {
            let run = run_of[d.dispatch_id.as_str()].as_ref();
            if unsettled.iter().any(|u| u.dispatch_id == d.dispatch_id) {
                // Unknown obsolete work needs discovery; running work needs
                // independent cancellation recovery, including failed requests.
                Some(
                    stop_due(d)
                        .unwrap_or(now.saturating_add(RETRY))
                        .max(now.saturating_add(1)),
                )
            } else if run.is_some_and(failed) {
                None
            } else {
                Some(lapses(d, run, config))
            }
        })
        .chain((seen.stale.len() > 1).then(|| now.saturating_add(1)))
        .filter(|t| *t > now)
        .min();
    Ok(seen)
}

/// The moment to look again: what was observed, and what this pass itself
/// changed in the record (a dispatch just sent, a stop just asked).
pub(super) fn deadline(f: &Facts, dispatches: &[Dispatch], now: u64) -> Option<u64> {
    let start = f.settings.deferred.start_timeout;
    dispatches
        .iter()
        .filter(|d| {
            !f.dispatches
                .iter()
                .any(|o| o.dispatch_id == d.dispatch_id && o.cancel_attempted == d.cancel_attempted)
        })
        .flat_map(|d| {
            [
                // Once this request has taken its turn, give other due
                // cancellations and branch repair/review work a prompt pass.
                Some(if d.cancel_attempted.is_some() {
                    now.saturating_add(1)
                } else {
                    d.sent_at.saturating_add(start)
                }),
                stop_due(d),
            ]
        })
        .flatten()
        .chain(f.deferred_wake)
        .filter(|t| *t > now)
        .min()
}

fn names(f: &Facts, wanted: impl Fn(&Deferral) -> bool) -> Vec<String> {
    f.deferred
        .iter()
        .filter(|(_, d)| wanted(d))
        .map(|(n, _)| n.clone())
        .collect()
}

/// Review is ready: start whatever is not started. The caller has already
/// sent red checks and failed judgments to a fix.
pub(super) fn start(f: &Facts) -> Option<Decision> {
    let unstarted = names(f, |d| *d == Deferral::Unstarted);
    (!unstarted.is_empty()).then(|| {
        at(
            Stage::Ci,
            Step::StartDeferred(unstarted),
            "Review is ready: starting the deferred checks",
        )
    })
}

/// No reviewer is configured, so nothing will ever make review "ready" in the
/// ordinary way; the deferred checks start when nothing else is open.
pub(super) fn without_reviewer(f: &Facts, red: bool, decision: &Decision) -> Option<Decision> {
    (f.settings.reviewers.is_empty()
        && f.open_threads == 0
        && !f.changes_requested
        && !red
        && matches!(decision.1, Step::Wait { .. })
        && decision.0 == Stage::Review)
        .then(|| start(f))
        .flatten()
}

/// Landing waits for evidence from every deferred check.
pub(super) fn gate(f: &Facts) -> Option<Decision> {
    let missing: Vec<_> = f
        .deferred
        .iter()
        .filter(|(_, d)| !matches!(d, Deferral::Done { .. }))
        .collect();
    if missing.is_empty() {
        return None;
    }
    let wake = missing
        .iter()
        .filter_map(|(_, d)| match d {
            Deferral::InFlight { wake } | Deferral::Stopping { wake } => Some(*wake),
            _ => None,
        })
        .min();
    let list = missing
        .iter()
        .map(|(n, _)| n.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let why = if missing.iter().any(|(_, d)| **d == Deferral::Exhausted) {
        format!("Deferred checks lost too many times: {list}")
    } else {
        format!("Waiting for deferred checks: {list}")
    };
    Some(wait(Stage::Ci, wake, &why))
}

/// Every configured check's evidence, read afresh: the owned run and the
/// check run of its own job, which the caller must then see attested.
pub(crate) fn verify<G: Read + Actions + ?Sized>(
    github: &G,
    f: &Facts,
    now: u64,
    prove: &dyn Fn(&Proof) -> std::result::Result<bool, ApiError>,
) -> Result<Vec<Proof>> {
    let seen = observe(github, f, now, prove)?;
    if seen
        .deferrals
        .values()
        .any(|d| matches!(d, Deferral::Stopping { .. }))
    {
        return Err("deferred work still has unresolved ownership".into());
    }
    f.settings
        .deferred
        .checks
        .keys()
        .map(|name| {
            seen.proofs
                .get(name)
                .cloned()
                .ok_or_else(|| format!("deferred check {name:?} has no successful evidence").into())
        })
        .collect()
}

fn input(f: &Facts, check: &str, dispatch_id: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("pr".into(), f.number.to_string()),
        ("head".into(), f.revision.head.clone()),
        ("base".into(), f.revision.base.clone()),
        ("check".into(), check.into()),
        ("dispatch_id".into(), dispatch_id.into()),
    ])
}

/// Send the dispatches. Each is saved before it is sent, and a send that fails
/// leaves it saved: the response may have been lost after GitHub accepted it,
/// so it is looked for by dispatch id and only sent again once it has lapsed.
pub(super) fn begin<G: Write>(
    pass: &Pass<'_>,
    github: &G,
    f: &Facts,
    wanted: &[String],
    record: &mut Record,
    data: &Data,
) -> Result<()> {
    let config = &f.settings.deferred;
    for name in wanted {
        let start = config
            .checks
            .get(name)
            .ok_or("deferred check is not configured")?;
        let mine = |d: &&Dispatch| &d.check == name && d.head == f.revision.head;
        let sent = record.dispatches.iter().filter(mine).count();
        if record.dispatches.iter().filter(mine).any(|d| {
            d.cancel_asked.is_none() && d.sent_at.saturating_add(config.start_timeout) > pass.now
        }) || sent >= config.attempts as usize
        {
            continue;
        }
        record.sequence = record
            .sequence
            .checked_add(1)
            .ok_or("dispatch sequence exhausted")?;
        let dispatch_id = format!(
            "{}-{}-{}",
            f.number,
            record.sequence,
            f.revision.head.get(..12).unwrap_or(&f.revision.head)
        );
        record.dispatches.push(Dispatch {
            check: name.clone(),
            workflow: start.workflow.clone(),
            git_ref: start
                .git_ref
                .clone()
                .unwrap_or_else(|| f.default_branch.clone()),
            head: f.revision.head.clone(),
            dispatch_id: dispatch_id.clone(),
            sent_at: pass.now,
            run: None,
            cancel_asked: None,
            cancel_attempted: None,
            vacated: false,
        });
        data.save(f.number, record)?;
        github.dispatch(
            &f.repo.to_string(),
            &start.workflow,
            &record.dispatches.last().expect("just saved").git_ref,
            &input(f, name, &dispatch_id),
        )?;
    }
    Ok(())
}

/// Ask GitHub to stop one run and remember when. Asking is not stopping: the
/// dispatch stays until its run is seen finished, and is asked again.
/// A run a pause or a hold stops (one of `f.deferred_running`, which only
/// they ask to stop) is marked vacated with the attempt.
pub(super) fn cancel<G: Write>(
    github: &G,
    f: &Facts,
    dispatch_id: &str,
    now: u64,
    record: &mut Record,
    data: &Data,
) -> Result<()> {
    let vacated = f.deferred_running.iter().any(|n| n == dispatch_id);
    ask(
        github,
        &f.repo.to_string(),
        f.number,
        dispatch_id,
        now,
        vacated,
        record,
        data,
    )
}

#[allow(clippy::too_many_arguments)]
fn ask<G: Write>(
    github: &G,
    repo: &str,
    pr: u64,
    dispatch_id: &str,
    now: u64,
    vacated: bool,
    record: &mut Record,
    data: &Data,
) -> Result<()> {
    let d = record
        .dispatches
        .iter_mut()
        .find(|d| d.dispatch_id == dispatch_id)
        .ok_or("dispatch missing")?;
    let run = d.run.ok_or("run not found")?;
    d.cancel_attempted = Some(now);
    d.vacated |= vacated;
    data.save(pr, record)?;
    github.cancel_run(repo, run)?;
    let d = record
        .dispatches
        .iter_mut()
        .find(|d| d.dispatch_id == dispatch_id)
        .expect("saved dispatch");
    d.cancel_asked = Some(now);
    data.save(pr, record)?;
    Ok(())
}

/// A PR no longer open lands nothing, and no decision of the flow reads it
/// again: its owned runs still going are asked to stop, again each `RETRY`,
/// and each is forgotten once its run is seen finished. One never seen is
/// looked for until `start_timeout` lapses and then forgotten: with nothing
/// left to land or replace it, no wait is worth a listing on every pass. The
/// stop is a vacating one: should the PR be reopened first, it spends none of
/// the check's attempts.
pub(super) fn abandon<G: Write>(
    github: &G,
    repo: &str,
    pr: u64,
    record: &mut Record,
    data: &Data,
    config: &DeferredConfig,
    now: u64,
) -> Result<()> {
    let run_of = runs(github, repo, &record.dispatches)?;
    let mut finished = BTreeSet::new();
    for d in record.dispatches.clone() {
        match &run_of[&d.dispatch_id] {
            Some(run) if run.status != "completed" => {
                if let Some(saved) = record
                    .dispatches
                    .iter_mut()
                    .find(|o| o.dispatch_id == d.dispatch_id)
                {
                    saved.run = Some(run.id);
                }
                if stop_due(&d).is_none_or(|t| now >= t) {
                    ask(github, repo, pr, &d.dispatch_id, now, true, record, data)?;
                }
            }
            // Finished, or its saved run is gone: settled either way.
            Some(_) => {
                finished.insert(d.dispatch_id);
            }
            None if d.run.is_some() || now >= d.sent_at.saturating_add(config.start_timeout) => {
                finished.insert(d.dispatch_id);
            }
            None => {}
        }
    }
    let before = record.dispatches.len();
    record
        .dispatches
        .retain(|d| !finished.contains(&d.dispatch_id));
    if record.dispatches.len() != before {
        data.save(pr, record)?;
    }
    Ok(())
}
