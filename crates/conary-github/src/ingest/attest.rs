//! Check-run attestation verification for ingest.
//!
//! Runs before the ledger writer lock is taken in [`super::gather`] (and before
//! calling [`super::record`] for ungathered, retargeted, or closed PRs in
//! [`super::sync`]) so artifact downloads and OIDC checks never stall other
//! writers. Invalid, untrusted, or tampered attestations fail closed and never
//! fall back to unattested CI as verified evidence.

use std::collections::HashMap;

use conary_core::ledger::Change;
use conary_core::op::{Attest, CheckKind, Repo};
use conary_core::{CommitId, RevisionId};

use super::{Config, IngestError, run_result};
use crate::api::{CheckRun, PullRequest, Source};
use crate::attest::{self, Subject, Verify, service};
use crate::cache::{Cache, now_ms, trust_fingerprint};

/// Verification outcome for a completed check run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CheckAttest {
    /// The ledger already holds a verified CI attestation for this exact check
    /// run and revision, and current [`attest::Trust`] still trusts it. Skip
    /// emitting another `Evidence` op (and make zero HTTP calls).
    SkipAlreadyAttested,
    /// Newly verified CI or service producer attestation to attach to the
    /// emitted `Evidence` op.
    Verified(Attest),
}

/// Verifies attestations for completed check runs on `pr` at `revision`.
///
/// Only GitHub API errors ([`IngestError::Api`]) propagate; verification
/// refusals leave the run unattested (fail closed). When `cache` is provided,
/// clean verification refusals on completed successful GitHub Actions check
/// runs are cached by `(repo, check_run_id, tree, trust_hash)` until tree,
/// trust configuration, or TTL changes; service statements and API errors are
/// never cached.
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_runs(
    source: &dyn Source,
    forge: &dyn Verify,
    config: &Config,
    repo: &Repo,
    pr: &PullRequest,
    base: &CommitId,
    head: &CommitId,
    revision: RevisionId,
    check_runs: &[CheckRun],
    since: Option<&str>,
    existing: Option<&Change>,
    cache: Option<&Cache>,
) -> Result<HashMap<u64, CheckAttest>, IngestError> {
    let Some(trust) = config.trust.as_ref() else {
        return Ok(HashMap::new());
    };
    let full = repo.to_string();
    let trust_hash = cache
        .filter(|_| !trust.signers.is_empty())
        .map(|_| trust_fingerprint(trust));
    let mut head_tree: Option<String> = None;
    let mut merge_tree: Option<String> = None;
    let mut out = HashMap::new();

    for run in check_runs {
        if since.is_some_and(|s| run.started_at.as_deref().is_none_or(|t| t < s)) {
            continue;
        }
        let Some(found) = run_result(run) else {
            continue;
        };
        if let Some(text) = service::carried(run) {
            let tree = match &head_tree {
                Some(t) => t,
                None => head_tree.insert(forge.tree(&full, head.as_str())?),
            };
            let subject = if is_service_negative(text) {
                Subject::Negative {
                    base: base.as_str(),
                    head: head.as_str(),
                }
            } else {
                Subject::Commit {
                    commit: head.as_str(),
                    tree,
                    definition: None,
                }
            };
            if let Ok(a) = attest::attested(forge, source, repo, subject, run, trust)? {
                out.insert(run.id, CheckAttest::Verified(a.attest));
            }
        } else if run.by_actions()
            && run.conclusion.as_deref() == Some("success")
            && !trust.signers.is_empty()
        {
            let already = existing.is_some_and(|c| {
                c.evidence.iter().any(|e| {
                    e.revision == revision
                        && e.kind == CheckKind::Ci
                        && e.check == found.check
                        && e.result == found.result
                        && e.source == found.source
                        && e.attest
                            .as_ref()
                            .is_some_and(|a| trust.holds(a) && attest::stands_for(a, run))
                })
            });
            if already {
                out.insert(run.id, CheckAttest::SkipAlreadyAttested);
                continue;
            }
            if let Some(merge_sha) = pr.merge_commit_sha.as_deref() {
                let tree = match &merge_tree {
                    Some(t) => t,
                    None => merge_tree.insert(forge.tree(&full, merge_sha)?),
                };
                if let (Some(c), Some(hash)) = (cache, trust_hash.as_deref())
                    && c.has_attest_miss(repo, run.id, tree, hash)
                {
                    continue;
                }
                let subject = Subject::Revision {
                    base: base.as_str(),
                    head: head.as_str(),
                    tree,
                };
                match attest::attested(forge, source, repo, subject, run, trust)? {
                    Ok(a) => {
                        out.insert(run.id, CheckAttest::Verified(a.attest));
                    }
                    Err(_) => {
                        if let (Some(c), Some(hash)) = (cache, trust_hash.as_deref()) {
                            c.keep_attest_miss(repo, run.id, tree, hash, now_ms());
                        }
                    }
                }
            }
        }
    }

    Ok(out)
}

/// Whether a check run's statement text names a negative run (either a raw
/// `conary negative v1` header or a `conary service v1` statement whose
/// `revision.base` is set).
fn is_service_negative(text: &str) -> bool {
    if text.starts_with("conary negative v1\n") {
        return true;
    }
    let mut lines = text.lines();
    let (Some(service::HEADER), Some(predicate)) = (lines.next(), lines.next()) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(predicate)
        .ok()
        .and_then(|v| v.get("revision")?.get("base")?.as_str().map(|_| true))
        .unwrap_or(false)
}
