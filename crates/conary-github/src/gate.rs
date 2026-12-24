//! Stateless PR merge gate (`docs/CANON.md`): evaluates a pull request's risk
//! class, monotonic label raises (from immutable GitHub timeline history),
//! live trunk & ordered candidate merge-parent binding, attested exact-tree CI
//! and negative-run evidence, and authorized non-author human approvals plus
//! candidate-bound judgments for `R2` changes—without requiring a local ledger.

use std::collections::{BTreeMap, BTreeSet};

use conary_core::op::{Outcome, Repo};
use conary_core::policy::{Class, Classified, Policy, REVIEW_LABEL};
use conary_core::{CommitId, RevisionId};
use serde::{Deserialize, Serialize};

use crate::account::Accounts;
use crate::api::{ApiError, CheckRun, Source};
use crate::attest::{self, Subject, Trust, Verify, service};
use crate::ingest;

mod checks;

use checks::{
    RunKey, has_undated_retarget, inspect_latest, is_service_negative, monotonic_raises,
    select_latest_runs, strictly_after_retarget, valid_authorized_approvals,
};

#[derive(Debug)]
pub enum GateError {
    Api(ApiError),
    InvalidCommit(String),
    /// The PR's head, base, state, merge commit, raises, or trunk tip moved
    /// during evaluation.
    Moved {
        pr: u64,
        expected: String,
        actual: String,
    },
}

impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api(e) => e.fmt(f),
            Self::InvalidCommit(e) => write!(f, "invalid commit id: {e}"),
            Self::Moved {
                pr,
                expected,
                actual,
            } => write!(f, "#{pr} moved from {expected} to {actual}"),
        }
    }
}

impl std::error::Error for GateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Api(e) => Some(e),
            Self::InvalidCommit(_) | Self::Moved { .. } => None,
        }
    }
}

impl From<ApiError> for GateError {
    fn from(e: ApiError) -> Self {
        Self::Api(e)
    }
}

/// Final gate decision for a pull request at its candidate revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    /// `R0`/`R1` (and not `review`-raised) with all required exact-tree
    /// attested evidence: eligible to merge automatically without human approval.
    AllowAuto,
    /// `R2` or `review`-raised with all required exact-tree evidence, required
    /// candidate-bound judgment (for `R2`), and at least one authorized
    /// non-author human approval bound to exact candidate head and live trunk.
    AllowApproved,
    /// `R2` or `review`-raised change whose automated checks/evidence/judgments
    /// are clean, waiting on authorized non-author human approval bound to head
    /// and live trunk.
    NeedsHuman,
    /// Missing/invalid exact-tree attested evidence, missing required judgment,
    /// failing/pending check, stale/unmergeable candidate tree, closed PR, or
    /// non-trunk base.
    Blocked,
}

impl Verdict {
    pub fn allows_merge(self) -> bool {
        matches!(self, Self::AllowAuto | Self::AllowApproved)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::AllowAuto => "allow-auto",
            Self::AllowApproved => "allow-approved",
            Self::NeedsHuman => "needs-human",
            Self::Blocked => "blocked",
        }
    }
}

/// Summary of a verified attestation counted by the gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedEvidence {
    pub check: String,
    pub run_id: u64,
    pub result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// An authorized non-author human approval bound to exact `head` and live `trunk`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub login: String,
    pub id: u64,
    pub commit_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<String>,
}

/// Inputs controlling stateless gate evaluation.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// If set, refuse when the PR's current head differs from this SHA.
    pub expected_head: Option<String>,
    /// Authorized human reviewer accounts (matched by numeric ID) whose
    /// approvals may satisfy `R2` or `review` requirements. When empty, no
    /// human review qualifies (fail closed for `R2` / `review`).
    pub authorized_approvers: Accounts,
    /// Trusted `conary service v1` check names explicitly authorized (and
    /// required, when non-empty) as positive candidate-tree CI evidence bound
    /// to `(merge_commit, candidate_tree)`. When empty, mandatory positive CI
    /// must come from a GitHub Actions `Subject::Revision` attestation—other
    /// service checks (such as reviews or linters) never satisfy CI.
    pub positive_checks: Vec<String>,
    /// Trusted `conary service v1` check names whose passing attestation bound
    /// to `(merge_commit, candidate_tree)` is required for `R2` changes. When
    /// empty, `R2` changes fail closed (every `R2` landing requires a passing
    /// candidate-bound judgment).
    pub judgment_checks: Vec<String>,
    /// GitHub Actions check-run names to ignore when inspecting failing/pending
    /// checks (strictly scoped to `github-actions`, e.g. the running gate job).
    pub ignore_checks: Vec<String>,
    /// Commit status contexts to ignore when inspecting failing/pending
    /// statuses (e.g. `conary/gate` itself when posted as a commit status).
    pub ignore_statuses: Vec<String>,
}

/// Full stateless evaluation report for a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub repo: String,
    pub pr: u64,
    pub base: String,
    pub head: String,
    pub trunk: String,
    pub revision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_tree: Option<String>,
    pub policy_digest: String,
    pub classified: Classified,
    pub fork: bool,
    pub verdict: Verdict,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub positive: Vec<VerifiedEvidence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub negative: Vec<VerifiedEvidence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub judgments: Vec<VerifiedEvidence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approvals: Vec<Approval>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failing_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

/// Evaluate `repo#pr` statelessly against `policy`, `trust`, and `options`.
pub fn evaluate(
    source: &dyn Source,
    forge: &dyn Verify,
    policy: &Policy,
    trust: &Trust,
    repo: &Repo,
    pr_number: u64,
    options: &Options,
) -> Result<Decision, GateError> {
    let full = repo.to_string();
    let default_branch = forge.default_branch(&full)?;
    let trunk = forge.branch(&full, &default_branch)?.ok_or_else(|| {
        ApiError::new(format!("{full}: default branch {default_branch:?} missing"))
    })?;
    let trunk_id = parse_commit(&trunk)?;

    let pr = source.pull(&full, pr_number)?;
    if let Some(expected) = &options.expected_head
        && pr.head.sha != *expected
    {
        return Err(GateError::Moved {
            pr: pr_number,
            expected: expected.clone(),
            actual: pr.head.sha,
        });
    }

    let head = parse_commit(&pr.head.sha)?;
    let base_sha = source.merge_base(&full, trunk_id.as_str(), head.as_str())?;
    let base = parse_commit(&base_sha)?;
    let revision = RevisionId::new(&base, &head);
    let fork = !ingest::own_head(&pr, repo);

    let mut files = source.files(&full, base.as_str(), head.as_str())?;
    let timeline = source.timeline(&full, pr_number)?;
    let check_runs = source.check_runs(&full, head.as_str())?;
    let statuses = source.statuses(&full, head.as_str())?;
    let reviews = source.reviews(&full, pr_number)?;

    let mut blocking_reasons = Vec::new();
    let mut human_reasons = Vec::new();

    if pr.state != "open" {
        blocking_reasons.push(format!("PR is {}, not open", pr.state));
    }
    if !pr.targets_trunk() || pr.base.name != default_branch {
        blocking_reasons.push(format!(
            "PR targets {:?}, not the default branch {:?}",
            pr.base.name, default_branch
        ));
    }
    if has_undated_retarget(&timeline) {
        blocking_reasons.push(
            "PR timeline contains an undated `base_ref_changed` retarget event; cannot verify post-retarget evidence chronology".into(),
        );
    }

    // Bind candidate merge commit strictly to ordered live `[trunk, head]`
    // parents and resolve its exact tree. A stale or reversed-parent merge
    // commit never counts as exact-tree evidence.
    let candidate_tree = match pr.merge_commit_sha.as_deref() {
        Some(merge_sha) => {
            let merge_commit = source.commit(&full, merge_sha)?;
            let parents: Vec<&str> = merge_commit
                .parents
                .iter()
                .map(|p| p.sha.as_str())
                .collect();
            let valid_parents = parents.as_slice() == [trunk_id.as_str(), head.as_str()];
            if !valid_parents {
                blocking_reasons.push(format!(
                    "candidate merge commit {} is stale or does not bind ordered parents [trunk {}, head {}]",
                    &merge_sha[..merge_sha.len().min(12)],
                    &trunk[..trunk.len().min(12)],
                    &pr.head.sha[..pr.head.sha.len().min(12)],
                ));
                None
            } else {
                // Also inspect the live-trunk-to-candidate diff so protected
                // paths introduced by a trunk rename (e.g. trunk renamed
                // `guide.md` -> `AGENTS.md` while PR edited `guide.md`)
                // always classify as R2.
                let cand_files = source.files(&full, trunk_id.as_str(), merge_sha)?;
                files.cut |= cand_files.cut;
                for p in cand_files.files {
                    if !files.files.contains(&p) {
                        files.files.push(p);
                    }
                }
                Some(forge.tree(&full, merge_sha)?)
            }
        }
        None => {
            blocking_reasons.push(
                "PR has no mergeable candidate tree (merge conflict or pending mergeability)"
                    .into(),
            );
            None
        }
    };

    // Monotonic label persistence: any `r2` or `review` label currently on the
    // PR OR ever added in its immutable GitHub timeline permanently raises it.
    let raised = monotonic_raises(&pr, &timeline);
    let classified = policy.classify(repo, &files).raise(raised.clone());
    let needs_human_approval =
        classified.class == Class::R2 || classified.raised.iter().any(|l| l == REVIEW_LABEL);

    let since = ingest::retargeted(&timeline);
    let ignored_checks: BTreeSet<&str> = options.ignore_checks.iter().map(String::as_str).collect();
    let ignored_statuses: BTreeSet<&str> =
        options.ignore_statuses.iter().map(String::as_str).collect();

    let latest = select_latest_runs(&check_runs, since.as_deref(), &ignored_checks);
    let (failing_checks, pending_checks) =
        inspect_latest(&latest, &statuses, since.as_deref(), &ignored_statuses);

    if !failing_checks.is_empty() {
        blocking_reasons.push(format!("failing checks: {}", failing_checks.join(", ")));
    }
    if !pending_checks.is_empty() {
        blocking_reasons.push(format!("pending checks: {}", pending_checks.join(", ")));
    }

    let positive_set: BTreeSet<&str> = options.positive_checks.iter().map(String::as_str).collect();
    let judgment_set: BTreeSet<&str> = options.judgment_checks.iter().map(String::as_str).collect();

    let ctx = EvidenceContext {
        forge,
        source,
        repo,
        trust,
        base: &base,
        head: &head,
        trunk: &trunk_id,
        merge_sha: pr.merge_commit_sha.as_deref(),
        candidate_tree: candidate_tree.as_deref(),
        class: classified.class,
        positive_set: &positive_set,
        judgment_set: &judgment_set,
    };
    let mut verified = collect_verified_evidence(&ctx, &latest, since.as_deref())?;

    // Every change—including documentation and R2—requires exact-tree attested
    // positive CI evidence and a verified negative proof (`fail` or `none`).
    if verified.positive.is_empty() {
        if fork {
            blocking_reasons.push(
                "fork PR has no attested CI evidence for the exact candidate tree (forks receive no OIDC token)".into(),
            );
        } else {
            blocking_reasons
                .push("missing attested CI gate evidence for the exact candidate tree".into());
        }
    }
    for required in &options.positive_checks {
        if judgment_set.contains(required.as_str()) {
            blocking_reasons.push(format!(
                "check `{required}` cannot be configured as both a judgment check and a positive CI check"
            ));
        } else if !verified.service_positive_names.contains(required.as_str()) {
            blocking_reasons.push(format!(
                "missing required attested service positive check `{required}` for exact candidate tree"
            ));
        }
    }
    if verified.negative.is_empty() {
        blocking_reasons.push(
            "missing attested negative-run proof (`fail` or `none`) for this revision".into(),
        );
    }

    // R2 always requires a configured passing judgment bound to exact
    // `(merge_commit, candidate_tree)`.
    if classified.class == Class::R2 {
        if options.judgment_checks.is_empty() {
            blocking_reasons.push(
                "class R2 requires at least one configured judgment check (`--judgment-check`) bound to candidate tree and trunk".into(),
            );
        } else {
            let passed_judgments: BTreeSet<&str> = verified
                .judgments
                .iter()
                .map(|j| j.check.as_str())
                .collect();
            for required in &options.judgment_checks {
                if !passed_judgments.contains(required.as_str()) {
                    blocking_reasons.push(format!(
                        "class R2 missing attested judgment `{required}` for exact candidate tree"
                    ));
                }
            }
        }
    }

    // Bind human approvals for R2/review explicitly to exact `head` AND a
    // single unambiguous structured directive (`conary-approve: trunk=<sha>` or
    // `conary-approve: candidate=<sha>`) in the review body.
    let mut approvals = valid_authorized_approvals(
        &pr,
        &reviews,
        since.as_deref(),
        trunk_id.as_str(),
        pr.merge_commit_sha.as_deref(),
        &options.authorized_approvers,
    );
    let approval_prompt = || {
        if options.authorized_approvers.is_empty() {
            "no authorized human approvers configured (`--approver LOGIN:ID`); refusing R2/review landing".into()
        } else if classified.class == Class::R2 {
            match &classified.because {
                Some(b) => format!(
                    "class R2 ({b}) requires authorized non-author human approval bound to head with `conary-approve: trunk={}`",
                    trunk_id.as_str()
                ),
                None => format!(
                    "class R2 requires authorized non-author human approval bound to head with `conary-approve: trunk={}`",
                    trunk_id.as_str()
                ),
            }
        } else {
            format!(
                "label `review` requires authorized non-author human approval bound to head with `conary-approve: trunk={}`",
                trunk_id.as_str()
            )
        }
    };
    if needs_human_approval && approvals.is_empty() {
        let why = approval_prompt();
        if options.authorized_approvers.is_empty() {
            blocking_reasons.push(why);
        } else {
            human_reasons.push(why);
        }
    }

    // Re-read PR, timeline, default branch, and live trunk to catch any
    // concurrent push, retarget, close, label raise, default-branch change, or
    // trunk movement.
    let verify_pr_unchanged = || -> Result<crate::api::PullRequest, GateError> {
        let pr_now = source.pull(&full, pr_number)?;
        if pr_now.head.sha != pr.head.sha {
            return Err(GateError::Moved {
                pr: pr_number,
                expected: pr.head.sha.clone(),
                actual: pr_now.head.sha,
            });
        }
        if pr_now.base.sha != pr.base.sha
            || pr_now.base.name != pr.base.name
            || pr_now.state != pr.state
            || pr_now.merge_commit_sha != pr.merge_commit_sha
            || pr_now.targets_trunk() != pr.targets_trunk()
        {
            return Err(GateError::Moved {
                pr: pr_number,
                expected: format!(
                    "state={} base={}:{} targets_trunk={} merge={}",
                    pr.state,
                    pr.base.name,
                    pr.base.sha,
                    pr.targets_trunk(),
                    pr.merge_commit_sha.as_deref().unwrap_or("none")
                ),
                actual: format!(
                    "state={} base={}:{} targets_trunk={} merge={}",
                    pr_now.state,
                    pr_now.base.name,
                    pr_now.base.sha,
                    pr_now.targets_trunk(),
                    pr_now.merge_commit_sha.as_deref().unwrap_or("none")
                ),
            });
        }
        let timeline_now = source.timeline(&full, pr_number)?;
        if has_undated_retarget(&timeline_now) != has_undated_retarget(&timeline) {
            return Err(GateError::Moved {
                pr: pr_number,
                expected: "timeline retarget timestamps unchanged".into(),
                actual: "undated base_ref_changed appeared".into(),
            });
        }
        let raised_now = monotonic_raises(&pr_now, &timeline_now);
        if raised_now != raised {
            return Err(GateError::Moved {
                pr: pr_number,
                expected: format!("raised={raised:?}"),
                actual: format!("raised={raised_now:?}"),
            });
        }
        let since_now = ingest::retargeted(&timeline_now);
        if since_now != since {
            return Err(GateError::Moved {
                pr: pr_number,
                expected: format!("retargeted={since:?}"),
                actual: format!("retargeted={since_now:?}"),
            });
        }
        let default_branch_now = forge.default_branch(&full)?;
        if default_branch_now != default_branch {
            return Err(GateError::Moved {
                pr: pr_number,
                expected: format!("default_branch={default_branch}"),
                actual: format!("default_branch={default_branch_now}"),
            });
        }
        let trunk_now = forge.branch(&full, &default_branch_now)?.ok_or_else(|| {
            ApiError::new(format!(
                "{full}: default branch {default_branch_now:?} missing"
            ))
        })?;
        if trunk_now != trunk {
            return Err(GateError::Moved {
                pr: pr_number,
                expected: trunk.clone(),
                actual: trunk_now,
            });
        }
        Ok(pr_now)
    };

    let pr_after = verify_pr_unchanged()?;

    // Before issuing an allow verdict, re-read all decision-relevant check
    // runs, commit statuses, and reviews and re-verify every counted service
    // and Actions attestation against the fresh payloads, then re-verify PR /
    // timeline / default-branch / trunk stability AFTER the expensive check
    // pass so concurrent label raises or trunk moves during check retrieval
    // cannot slip past the gate.
    let mut failing_checks = failing_checks;
    let mut pending_checks = pending_checks;
    if blocking_reasons.is_empty() && human_reasons.is_empty() {
        let check_runs_after = source.check_runs(&full, head.as_str())?;
        let statuses_after = source.statuses(&full, head.as_str())?;
        let latest_after = select_latest_runs(&check_runs_after, since.as_deref(), &ignored_checks);
        let (failing_after, pending_after) = inspect_latest(
            &latest_after,
            &statuses_after,
            since.as_deref(),
            &ignored_statuses,
        );
        if !failing_after.is_empty() {
            blocking_reasons.push(format!("failing checks: {}", failing_after.join(", ")));
            failing_checks = failing_after;
        }
        if !pending_after.is_empty() {
            blocking_reasons.push(format!("pending checks: {}", pending_after.join(", ")));
            pending_checks = pending_after;
        }

        verified = collect_verified_evidence(&ctx, &latest_after, since.as_deref())?;
        if verified.positive.is_empty() {
            blocking_reasons.push(
                "attested positive CI evidence was superseded or invalidated during evaluation"
                    .into(),
            );
        }
        for required in &options.positive_checks {
            if !verified.service_positive_names.contains(required.as_str()) {
                blocking_reasons.push(format!(
                    "required attested service positive check `{required}` was superseded or invalidated during evaluation"
                ));
            }
        }
        if verified.negative.is_empty() {
            blocking_reasons.push(
                "attested negative-run proof was superseded or invalidated during evaluation"
                    .into(),
            );
        }
        if classified.class == Class::R2 {
            let passed_judgments: BTreeSet<&str> = verified
                .judgments
                .iter()
                .map(|j| j.check.as_str())
                .collect();
            for required in &options.judgment_checks {
                if !passed_judgments.contains(required.as_str()) {
                    blocking_reasons.push(format!(
                        "required attested judgment `{required}` was superseded or invalidated during evaluation"
                    ));
                }
            }
        }

        if needs_human_approval {
            let reviews_after = source.reviews(&full, pr_number)?;
            approvals = valid_authorized_approvals(
                &pr_after,
                &reviews_after,
                since.as_deref(),
                trunk_id.as_str(),
                pr_after.merge_commit_sha.as_deref(),
                &options.authorized_approvers,
            );
            if approvals.is_empty() {
                human_reasons.push(approval_prompt());
            }
        }

        // Final stability check AFTER check/evidence/review revalidation so a
        // concurrent `r2` label, close, retarget, or trunk move during the
        // verification pass never slips through as `AllowAuto`/`AllowApproved`.
        if blocking_reasons.is_empty() && human_reasons.is_empty() {
            let _ = verify_pr_unchanged()?;
        }
    }

    let verdict = if !blocking_reasons.is_empty() {
        Verdict::Blocked
    } else if !human_reasons.is_empty() {
        Verdict::NeedsHuman
    } else if needs_human_approval {
        Verdict::AllowApproved
    } else {
        Verdict::AllowAuto
    };

    let mut reasons = blocking_reasons;
    reasons.extend(human_reasons);

    Ok(Decision {
        repo: full,
        pr: pr_number,
        base: base.to_string(),
        head: head.to_string(),
        trunk,
        revision: revision.to_string(),
        merge_commit: pr.merge_commit_sha,
        candidate_tree,
        policy_digest: policy.digest().to_owned(),
        classified,
        fork,
        verdict,
        positive: verified.positive,
        negative: verified.negative,
        judgments: verified.judgments,
        approvals,
        failing_checks,
        pending_checks,
        reasons,
    })
}

struct EvidenceContext<'a> {
    forge: &'a dyn Verify,
    source: &'a dyn Source,
    repo: &'a Repo,
    trust: &'a Trust,
    base: &'a CommitId,
    head: &'a CommitId,
    trunk: &'a CommitId,
    merge_sha: Option<&'a str>,
    candidate_tree: Option<&'a str>,
    class: Class,
    positive_set: &'a BTreeSet<&'a str>,
    judgment_set: &'a BTreeSet<&'a str>,
}

struct VerifiedSet {
    positive: Vec<VerifiedEvidence>,
    service_positive_names: BTreeSet<String>,
    negative: Vec<VerifiedEvidence>,
    judgments: Vec<VerifiedEvidence>,
}

/// Cryptographically verify evidence exclusively from the authoritative latest
/// check-run selection (`latest`), keeping verified service positive checks
/// distinct from Actions revision attestations.
fn collect_verified_evidence(
    ctx: &EvidenceContext<'_>,
    latest: &BTreeMap<RunKey<'_>, &CheckRun>,
    since: Option<&str>,
) -> Result<VerifiedSet, GateError> {
    let mut out = VerifiedSet {
        positive: Vec::new(),
        service_positive_names: BTreeSet::new(),
        negative: Vec::new(),
        judgments: Vec::new(),
    };

    for run in latest.values() {
        if run.status != "completed" || !strictly_after_retarget(run.started_at.as_deref(), since) {
            continue;
        }
        if let Some(text) = service::carried(run) {
            if is_service_negative(text) {
                let subject = Subject::Negative {
                    base: ctx.base.as_str(),
                    head: ctx.head.as_str(),
                };
                let r2_trunk_bound = ctx.class != Class::R2 || ctx.base == ctx.trunk;
                if r2_trunk_bound
                    && let Ok(a) =
                        attest::attested(ctx.forge, ctx.source, ctx.repo, subject, run, ctx.trust)?
                    && matches!(a.result, Outcome::Fail | Outcome::None)
                {
                    out.negative.push(VerifiedEvidence {
                        check: run.name.clone(),
                        run_id: run.id,
                        result: a.result.as_str().to_owned(),
                        url: run.html_url.clone(),
                    });
                }
            } else if run.conclusion.as_deref() == Some("success")
                && let (Some(merge_sha), Some(tree)) = (ctx.merge_sha, ctx.candidate_tree)
            {
                let subject = Subject::Commit {
                    commit: merge_sha,
                    tree,
                    definition: None,
                };
                if let Ok(a) =
                    attest::attested(ctx.forge, ctx.source, ctx.repo, subject, run, ctx.trust)?
                    && a.result == Outcome::Pass
                {
                    let ev = VerifiedEvidence {
                        check: run.name.clone(),
                        run_id: run.id,
                        result: a.result.as_str().to_owned(),
                        url: run.html_url.clone(),
                    };
                    if ctx.judgment_set.contains(run.name.as_str()) {
                        out.judgments.push(ev);
                    } else if ctx.positive_set.contains(run.name.as_str()) {
                        out.service_positive_names.insert(run.name.clone());
                        out.positive.push(ev);
                    }
                }
            }
            continue;
        }

        if !run.by_actions()
            || run.conclusion.as_deref() != Some("success")
            || ctx.trust.signers.is_empty()
        {
            continue;
        }

        let mut matched_positive = false;
        if let Some(tree) = ctx.candidate_tree {
            let subject = Subject::Revision {
                base: ctx.base.as_str(),
                head: ctx.head.as_str(),
                tree,
            };
            if let Ok(a) =
                attest::attested(ctx.forge, ctx.source, ctx.repo, subject, run, ctx.trust)?
                && a.result == Outcome::Pass
                && attest::skipped(&a.attest).is_ok_and(|s| s.is_empty())
            {
                let trunk_bound = ctx.class != Class::R2
                    || attest::token_sha(&a.attest).as_deref() == ctx.merge_sha;
                if trunk_bound {
                    out.positive.push(VerifiedEvidence {
                        check: run.name.clone(),
                        run_id: run.id,
                        result: a.result.as_str().to_owned(),
                        url: run.html_url.clone(),
                    });
                    matched_positive = true;
                }
            }
        }
        if !matched_positive {
            let subject = Subject::Negative {
                base: ctx.base.as_str(),
                head: ctx.head.as_str(),
            };
            if let Ok(a) =
                attest::attested(ctx.forge, ctx.source, ctx.repo, subject, run, ctx.trust)?
                && matches!(a.result, Outcome::Fail | Outcome::None)
            {
                let trunk_bound = ctx.class != Class::R2
                    || attest::token_sha(&a.attest).as_deref() == ctx.merge_sha;
                if trunk_bound {
                    out.negative.push(VerifiedEvidence {
                        check: run.name.clone(),
                        run_id: run.id,
                        result: a.result.as_str().to_owned(),
                        url: run.html_url.clone(),
                    });
                }
            }
        }
    }

    Ok(out)
}

fn parse_commit(sha: &str) -> Result<CommitId, GateError> {
    sha.parse()
        .map_err(|e: conary_core::ParseIdError| GateError::InvalidCommit(e.to_string()))
}

#[cfg(test)]
mod tests;
