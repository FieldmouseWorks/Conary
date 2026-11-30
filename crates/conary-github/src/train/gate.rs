//! A candidate's gate (`docs/DESIGN.md` section 4.7): the checks on its
//! commit, recorded as its evidence, and what they add up to. Any check's
//! failure is red, which needs no proof. Green rests on the required
//! checks, and each of their passes counts only with its producer's
//! attestation ([`crate::attest`]).

use std::collections::{BTreeMap, BTreeSet};

use conary_core::Store;
use conary_core::ledger::{Candidate, Invalid};
use conary_core::op::{Attest, Body, CheckKind};
use conary_core::store::StoreError;

use super::{Failed, Forge, Settings, TrainError};
use crate::api::{CheckRun, Source};
use crate::attest::{Subject, attested, skipped, stands_for};
use crate::ingest::{Config, run_result, status_result};

/// What a candidate's checks say so far.
pub(super) enum Gate {
    /// The checks it hasn't heard from yet, or whose passes aren't attested
    /// (and why): none named when no check has reported at all.
    Waiting(Vec<String>),
    Green,
    Red(Vec<Failure>),
}

/// A failed check, and the run that failed unless it's a status.
pub(super) struct Failure {
    pub(super) failed: Failed,
    pub(super) run: Option<CheckRun>,
}

/// A check's latest word on a commit.
enum Said<'a> {
    Pass(Option<&'a CheckRun>),
    Pending,
    Fail(Option<&'a CheckRun>, Option<String>),
}

/// Records the CI results on the candidate's commit, as ingest records a
/// PR's, and says what they add up to. Red once any check's latest result
/// is a failure, which a gating candidate's verdict is only once it has had
/// its second try ([`super::retry`]). Green once every check has passed, the
/// required ones among them, each required one's latest run a success its
/// producer attests. A required status can't be: no status carries an
/// attestation. A required CI result that skipped checks counts only once
/// each is a required check whose pass a service attests on this candidate. Waiting otherwise, with no check at all too, so a gate that
/// never starts, or never attests, is a stall, never a pass.
pub(super) fn gate(
    store: &mut Store,
    forge: &dyn Forge,
    source: &dyn Source,
    config: &Config,
    settings: &Settings,
    c: &Candidate,
) -> Result<Gate, TrainError> {
    let full = c.repo.to_string();
    let required = |name: &str| settings.require.iter().any(|r| r == name);
    // A run of a required check is its word only when it may attest it: a
    // GitHub Actions job, or one whose producer's signed statement holds
    // for the candidate. Another App's run that may not says nothing of it:
    // failed or still going, it can't turn the candidate red or keep it
    // pending, and passing beside a run that may attest the check, it can't
    // leave the candidate waiting on a pass nothing can attest. Passing with
    // no such run beside it, the candidate waits on the check either way,
    // and the gate still says why that run's pass doesn't count. A run that
    // may attest it counts only through its attestation, asked below.
    let attesting = |r: &CheckRun| {
        crate::attest::may_attest(
            r,
            Some(&settings.trust.producers),
            &c.repo,
            c.commit.as_str(),
        )
    };
    let all = source.check_runs(&full, c.commit.as_str())?;
    let answered: BTreeSet<&str> = all
        .iter()
        .filter(|r| required(&r.name) && attesting(r))
        .map(|r| r.name.as_str())
        .collect();
    let runs: Vec<_> = all
        .iter()
        .filter(|r| {
            let passed = r.status == "completed"
                && matches!(
                    r.conclusion.as_deref(),
                    Some("success" | "neutral" | "skipped")
                );
            !required(&r.name) || attesting(r) || passed && !answered.contains(r.name.as_str())
        })
        .cloned()
        .collect();
    // Newest first from GitHub; recorded in the order they happened. A
    // status of a required check can attest nothing, so it says nothing of
    // it, a failure included.
    let statuses: Vec<_> = source
        .statuses(&full, c.commit.as_str())?
        .into_iter()
        .filter(|s| {
            config.is_check(&s.context)
                && !settings
                    .require
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(&s.context))
        })
        .collect();

    // Each check's latest word. A run gives way only to a rerun of it: a
    // later run (GitHub's ids grow) with its name in its suite, so runs of
    // one name from two workflows or Apps each count. A status gives way to
    // a later one in its context, and statuses and runs never stand in for
    // each other.
    let mut latest: BTreeMap<(Option<u64>, &str), &CheckRun> = BTreeMap::new();
    for run in &runs {
        let check = (run.check_suite.as_ref().map(|s| s.id), run.name.as_str());
        if latest.get(&check).is_none_or(|old| run.id > old.id) {
            latest.insert(check, run);
        }
    }
    let mut said: Vec<(&str, Said)> = latest
        .into_values()
        .map(|run| {
            let s = match (run.status.as_str(), run.conclusion.as_deref()) {
                ("completed", Some("success" | "neutral" | "skipped")) => Said::Pass(Some(run)),
                ("completed", _) => Said::Fail(Some(run), run.html_url.clone()),
                _ => Said::Pending,
            };
            (run.name.as_str(), s)
        })
        .collect();
    // Newest first from GitHub: a context's first status is its latest.
    let mut contexts = BTreeSet::new();
    for status in &statuses {
        if contexts.insert(status.context.as_str()) {
            let s = match status.state.as_str() {
                "success" => Said::Pass(None),
                "pending" => Said::Pending,
                _ => Said::Fail(None, status.target_url.clone()),
            };
            said.push((&status.context, s));
        }
    }
    let failed: Vec<Failure> = said
        .iter()
        .filter_map(|(check, s)| match s {
            Said::Fail(run, url) => Some(Failure {
                failed: Failed {
                    check: (*check).to_owned(),
                    url: url.clone(),
                },
                run: run.cloned(),
            }),
            _ => None,
        })
        .collect();

    // A red gate needs no attestation; a required check's pass does.
    let mut attests: BTreeMap<u64, Attest> = BTreeMap::new();
    let mut unattested = Vec::new();
    // The required checks a service on the machine attests on this
    // candidate, and the required CI results that skipped some checks.
    let mut proved: BTreeSet<&str> = BTreeSet::new();
    let mut skips: Vec<(&str, Vec<String>)> = Vec::new();
    if failed.is_empty() {
        for (check, s) in &said {
            let Said::Pass(run) = s else { continue };
            if !settings.require.iter().any(|r| r == check) {
                continue;
            }
            let Some(run) = run else {
                unattested.push(format!("{check}: a status carries no attestation"));
                continue;
            };
            match attestation(forge, source, settings, c, run)? {
                Ok(attest) => {
                    match skipped(&attest) {
                        Ok(s) if s.is_empty() => {}
                        Ok(s) => skips.push((check, s)),
                        Err(why) => unattested.push(format!("{check}: {why}")),
                    }
                    if matches!(attest, Attest::Service { .. }) {
                        proved.insert(check);
                    }
                    attests.insert(run.id, attest);
                }
                Err(why) => unattested.push(format!("{check}: {why}")),
            }
        }
    }
    // A result that skipped checks says nothing about them: it counts only
    // once a required machine proof of this same commit and tree covers
    // each one, by name.
    for (check, skipped) in skips {
        let uncovered: Vec<&str> = skipped
            .iter()
            .map(String::as_str)
            .filter(|s| !proved.contains(s))
            .collect();
        if !uncovered.is_empty() {
            unattested.push(format!(
                "{check}: it skipped {}, which no required machine proof of this candidate attests",
                uncovered.join(", ")
            ));
        }
    }

    let mut ops = Vec::new();
    for run in &runs {
        let Some(f) = run_result(run) else { continue };
        ops.push(Body::CandidateEvidence {
            candidate: c.id,
            kind: CheckKind::Ci,
            check: f.check,
            result: f.result,
            source: f.source,
            attest: attests.get(&run.id).cloned(),
        });
    }
    for f in statuses.iter().rev().filter_map(status_result) {
        ops.push(Body::CandidateEvidence {
            candidate: c.id,
            kind: CheckKind::Ci,
            check: f.check,
            result: f.result,
            source: f.source,
            attest: None,
        });
    }
    if !ops.is_empty() {
        let mut writer = store.writer()?;
        for body in ops {
            match writer.record(body) {
                Ok(_) | Err(StoreError::Invalid(Invalid::Duplicate)) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    if !failed.is_empty() {
        return Ok(Gate::Red(failed));
    }
    let mut waiting: Vec<String> = said
        .iter()
        .filter(|(_, s)| matches!(s, Said::Pending))
        .map(|(check, _)| (*check).to_owned())
        .collect();
    waiting.extend(
        settings
            .require
            .iter()
            .filter(|r| !said.iter().any(|(check, _)| check == r))
            .cloned(),
    );
    waiting.extend(unattested);
    Ok(if said.is_empty() || !waiting.is_empty() {
        Gate::Waiting(waiting)
    } else {
        Gate::Green
    })
}

/// A required check run's attestation: the one its evidence already holds,
/// checked when it was recorded, while it's still what the run publishes
/// ([`stands_for`]), or one checked now.
fn attestation(
    forge: &dyn Forge,
    source: &dyn Source,
    settings: &Settings,
    c: &Candidate,
    run: &CheckRun,
) -> Result<Result<Attest, String>, TrainError> {
    if run.conclusion.as_deref() != Some("success") {
        return Ok(Err(format!(
            "it concluded {}, which attests nothing",
            run.conclusion.as_deref().unwrap_or("nothing")
        )));
    }
    // A publisher can reuse a link for another check, so keep the check
    // identity as well. Count it only while it's what the run publishes now
    // and its signer is still trusted.
    let kept = run.html_url.as_ref().and_then(|url| {
        c.evidence
            .iter()
            .filter(|e| &e.source == url && e.check == run.name)
            .filter_map(|e| e.attest.clone())
            .find(|a| stands_for(a, run) && settings.trust.holds(a))
    });
    if let Some(attest) = kept {
        return Ok(Ok(attest));
    }
    // The train configures no check's recipe: its checks are named only.
    let subject = Subject::Commit {
        commit: c.commit.as_str(),
        tree: c.tree.as_str(),
        definition: None,
    };
    Ok(attested(forge, source, &c.repo, subject, run, &settings.trust)?.map(|a| a.attest))
}
