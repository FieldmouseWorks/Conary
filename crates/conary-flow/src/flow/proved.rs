//! The CI reader's word on a required check (`evidence.require`) of a head
//! that lands itself: green only once each run of its name that the landing
//! gate reads is the attested pass the gate asks of it
//! ([`super::evidence::attested_pass`]). The reader admits a GitHub Actions
//! job of a required name for being a job ([`crate::attest::may_attest`]),
//! and a PR can make such a job itself, by editing a workflow; only the
//! job's attestation says the machine's signer ran it. Until it does, the
//! check reads pending, as not yet proved, and the PR waits on CI rather
//! than at the landing gate's refusal every pass.
//!
//! Each run's verdict is asked of GitHub once and kept in the PR's record,
//! by the run's id ([`super::Record::proved`]): a rerun is a new run, with
//! a new id, so a pass over runs it has seen asks GitHub nothing. A verdict
//! counts only under what it was found under ([`under`]). It's the reader's
//! alone: the landing gate checks each run again itself, and nothing kept
//! here is evidence.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::*;
use crate::api::CheckRun;
use crate::attest::Trust;

/// What the reader found of one required check run: whether it's the
/// attested pass the landing gate asks for, and what that was found under.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunVerdict {
    /// What it was found under ([`under`]): one found under anything else
    /// counts for nothing, and is found again.
    pub under: String,
    /// Why the run isn't the check's attested pass, or `None` once it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not: Option<String>,
}

/// What a green check of a required name reads as until each of its runs
/// is proved: pending, so named.
pub(super) const UNPROVED: &str = " (not yet proved)";

/// Each required check's runs proved as the landing gate asks, asking
/// GitHub of each run `kept` holds no verdict on, under what the machine
/// trusts now, and keeping what it answered there: one read of the head's
/// tree, at most, and the attestation's reads for each such run. A read
/// GitHub didn't answer is a degraded lookup of the check, which reads
/// pending, and is never kept; a check whose every run asked of was
/// answered is a lookup answered, which clears that. `kept` holds only the
/// runs read now after.
pub(crate) fn hydrate<G: Write>(
    github: &G,
    f: &mut Facts,
    evidence: Option<&Evidence>,
    kept: &mut BTreeMap<u64, RunVerdict>,
) {
    let repo = f.repo.to_string();
    let mut tree: Option<std::result::Result<String, String>> = None;
    prove(f, evidence, kept, |f, trust, run| {
        let tree = tree
            .get_or_insert_with(|| {
                github
                    .tree(&repo, &f.revision.head)
                    .map_err(|e| super::degraded::why(&e))
            })
            .clone();
        Some(tree.and_then(|tree| {
            super::evidence::attested_pass(github, f, trust, &f.revision.head, &tree, run)
                .map(|verdict| verdict.map(drop))
                .map_err(|e| super::degraded::why(&e))
        }))
    });
}

/// The same from `kept` alone, asking GitHub nothing: a run it holds no
/// verdict on is not yet proved. The scope's read before an effect
/// ([`super::scope`]) reads so, after the pass's own read kept what it
/// found.
pub(crate) fn hydrate_kept(
    f: &mut Facts,
    evidence: Option<&Evidence>,
    kept: &BTreeMap<u64, RunVerdict>,
) {
    prove(f, evidence, &mut kept.clone(), |_, _, _| None);
}

/// What [`hydrate`] and [`hydrate_kept`] share: `ask` answers a run's
/// verdict, or why GitHub didn't, or `None` when it doesn't ask. Every
/// required name with a run that isn't proved has its green checks pending.
fn prove(
    f: &mut Facts,
    evidence: Option<&Evidence>,
    kept: &mut BTreeMap<u64, RunVerdict>,
    mut ask: impl FnMut(
        &Facts,
        &Trust,
        &CheckRun,
    ) -> Option<std::result::Result<std::result::Result<(), String>, String>>,
) {
    // A train PR's head isn't asked its required checks: the train asks
    // them of its candidate ([`super::evidence::authorize`]). Keys or a
    // signer that don't read leave every check as it reads: the landing
    // gate names what's wrong with the machine, and the PR waits on that.
    let trust = evidence
        .filter(|_| !super::decide::by_train(f))
        .and_then(|e| Some((e, e.trust(&f.settings.producers).ok()?)));
    let Some((evidence, trust)) = trust else {
        kept.clear();
        return;
    };
    let runs: Vec<CheckRun> = f
        .effective_runs
        .iter()
        .filter(|r| {
            evidence.require.contains(&r.name)
                && !f.settings.deferred.checks.contains_key(&r.name)
                && green(r)
        })
        .cloned()
        .collect();
    let mut unproved = BTreeSet::new();
    let mut looked = BTreeSet::new();
    // The checks GitHub answered a lookup of, and those it didn't.
    let (mut answered, mut unanswered) = (BTreeSet::new(), BTreeSet::new());
    for run in &runs {
        looked.insert(run.id);
        let under = under(f, &trust, run);
        let not = match kept.get(&run.id).filter(|v| v.under == under) {
            Some(verdict) => verdict.not.clone(),
            None => match ask(f, &trust, run) {
                None => Some("its attestation wasn't read".into()),
                Some(Ok(answer)) => {
                    answered.insert(run.name.clone());
                    let not = answer.err();
                    kept.insert(
                        run.id,
                        RunVerdict {
                            under,
                            not: not.clone(),
                        },
                    );
                    not
                }
                Some(Err(why)) => {
                    unanswered.insert(run.name.clone());
                    kept.remove(&run.id);
                    f.reads.lookup(run.name.clone(), why.clone());
                    Some(why)
                }
            },
        };
        if not.is_some() {
            unproved.insert(run.name.clone());
        }
    }
    kept.retain(|id, _| looked.contains(id));
    for check in answered.difference(&unanswered) {
        f.reads.answered.insert(Degraded::Lookup {
            check: check.clone(),
        });
    }
    for check in &mut f.checks {
        if check.state == Ci::Green && unproved.contains(&check.name) {
            check.state = Ci::Pending;
            check.run = Place::Unplaced;
            check.name.push_str(UNPROVED);
        }
    }
}

/// A run the reader may read green: completed, and not a failure, a
/// cancellation or a timeout, which read otherwise whatever it attests.
fn green(run: &CheckRun) -> bool {
    run.status == "completed"
        && matches!(
            run.conclusion.as_deref(),
            Some("success" | "neutral" | "skipped")
        )
}

/// What a run's verdict depends on beside the run, its id and what GitHub
/// keeps of it: the machine's CI signer and fresh runners, the check's
/// definition as the machine selects it now, and the service statement the
/// run's output carries, with the producer keys it's checked against,
/// since a publisher can rewrite its output and the machine its keys.
/// Its SHA-256, in lowercase hex.
fn under(f: &Facts, trust: &Trust, run: &CheckRun) -> String {
    let statement = crate::attest::service::carried(run);
    let basis = serde_json::json!({
        "signer": trust.signer.to_string(),
        "fresh": trust.fresh,
        "definition": f.settings.recipe(&run.name).map(super::evidence::recipe_digest),
        "statement": statement.map(|s| super::evidence::receipt_digest(s.as_bytes())),
        "producers": statement.map(|_| trust.producers.fingerprint()),
    });
    super::evidence::receipt_digest(basis.to_string().as_bytes())
}
