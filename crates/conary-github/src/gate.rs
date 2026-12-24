//! Stateless PR merge gate (`docs/CANON.md`): evaluates a pull request's risk
//! class, monotonic label raises (including immutable GitHub timeline history),
//! attested exact-tree CI and negative-run evidence, and non-author human
//! approvals for `R2` / `review` changes—without requiring a local ledger.

use std::collections::{BTreeMap, BTreeSet};

use conary_core::op::{Outcome, Repo};
use conary_core::policy::{Class, Classified, Policy, REVIEW_LABEL, raises};
use conary_core::{CommitId, RevisionId};
use serde::{Deserialize, Serialize};

use crate::api::{ApiError, CheckRun, Event, PullRequest, Review, Source, Status};
use crate::attest::{self, Subject, Trust, Verify, service};
use crate::ingest;

#[derive(Debug)]
pub enum GateError {
    Api(ApiError),
    InvalidCommit(String),
    /// The PR's head SHA moved since the caller read it.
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
            } => write!(f, "#{pr}'s head moved from {expected} to {actual}"),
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
    /// `R0`/`R1` (and not `review`-raised) with all required attested evidence:
    /// eligible to merge automatically without human approval.
    AllowAuto,
    /// `R2` or `review`-raised with all required evidence and at least one
    /// valid non-author human approval bound to the exact candidate head.
    AllowApproved,
    /// `R2` or `review`-raised change whose automated checks/evidence are clean
    /// (no blocking failures), waiting on a non-author human approval on `head`.
    NeedsHuman,
    /// Missing/invalid attested evidence, failing check, unmergeable candidate
    /// tree, closed PR, or non-trunk base.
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

/// A non-author human approval bound to the exact candidate `head`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub login: String,
    pub id: u64,
    pub commit_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<String>,
}

/// Inputs controlling stateless gate evaluation.
#[derive(Debug, Clone)]
pub struct Options {
    /// If set, refuse when the PR's current head differs from this SHA.
    pub expected_head: Option<String>,
    /// Require an attested negative run (`fail` or `none`) for non-docs changes.
    /// Defaults to `true`.
    pub require_negative: bool,
    /// Check run or status names to ignore when checking for failing/pending
    /// runs (for example, the `conary/gate` check itself while running).
    pub ignore_checks: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            expected_head: None,
            require_negative: true,
            ignore_checks: Vec::new(),
        }
    }
}

/// Full stateless evaluation report for a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub repo: String,
    pub pr: u64,
    pub base: String,
    pub head: String,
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
    pub approvals: Vec<Approval>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failing_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

impl Decision {
    /// Render a concise Markdown summary suitable for a GitHub PR comment or
    /// Actions step summary.
    pub fn markdown(&self) -> String {
        let badge = match self.verdict {
            Verdict::AllowAuto => "ALLOW (auto-land)",
            Verdict::AllowApproved => "ALLOW (human approved)",
            Verdict::NeedsHuman => "NEEDS HUMAN APPROVAL",
            Verdict::Blocked => "BLOCKED",
        };
        let mut class_note = self.classified.class.to_string();
        if self.classified.docs {
            class_note.push_str(" (docs)");
        }
        if let Some(because) = &self.classified.because {
            class_note.push_str(&format!(" — `{because}`"));
        }
        let tree = self
            .candidate_tree
            .as_deref()
            .map(|t| format!("`{}`", &t[..t.len().min(12)]))
            .unwrap_or_else(|| "none".into());
        let pos = if self.positive.is_empty() {
            if self.classified.docs {
                "not required (docs-only)".into()
            } else {
                "missing".into()
            }
        } else {
            self.positive
                .iter()
                .map(|e| format!("`{}` ({})", e.check, e.result))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let neg = if self.negative.is_empty() {
            if self.classified.docs {
                "not required (docs-only)".into()
            } else {
                "missing".into()
            }
        } else {
            self.negative
                .iter()
                .map(|e| format!("`{}` ({})", e.check, e.result))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let approvals = if self.approvals.is_empty() {
            "none".into()
        } else {
            self.approvals
                .iter()
                .map(|a| format!("@{}", a.login))
                .collect::<Vec<_>>()
                .join(", ")
        };

        let mut out = String::new();
        out.push_str(&format!("### Conary Gate: **{badge}**\n\n"));
        out.push_str("| Field | Value |\n|---|---|\n");
        out.push_str(&format!("| Class | {class_note} |\n"));
        out.push_str(&format!(
            "| Head | `{}` |\n",
            &self.head[..self.head.len().min(12)]
        ));
        out.push_str(&format!("| Candidate Tree | {tree} |\n"));
        out.push_str(&format!("| Attested CI | {pos} |\n"));
        out.push_str(&format!("| Negative Proof | {neg} |\n"));
        out.push_str(&format!("| Human Approvals | {approvals} |\n"));
        if !self.reasons.is_empty() {
            out.push_str("\n**Reasons:**\n");
            for r in &self.reasons {
                out.push_str(&format!("- {r}\n"));
            }
        }
        out
    }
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
    let base_sha = source.merge_base(&full, &pr.base.sha, head.as_str())?;
    let base = parse_commit(&base_sha)?;
    let revision = RevisionId::new(&base, &head);
    let fork = !ingest::own_head(&pr, repo);

    let files = source.files(&full, base.as_str(), head.as_str())?;
    let timeline = source.timeline(&full, pr_number)?;
    let check_runs = source.check_runs(&full, head.as_str())?;
    let statuses = source.statuses(&full, head.as_str())?;
    let reviews = source.reviews(&full, pr_number)?;

    // Monotonic label persistence: any `r2` or `review` label currently on the
    // PR OR ever added in its immutable GitHub timeline permanently raises it.
    let raised = monotonic_raises(&pr, &timeline);
    let classified = policy.classify(repo, &files).raise(raised);
    let needs_human_approval =
        classified.class == Class::R2 || classified.raised.iter().any(|l| l == REVIEW_LABEL);

    let since = ingest::retargeted(&timeline);
    let ignored: BTreeSet<&str> = options.ignore_checks.iter().map(String::as_str).collect();

    let (failing_checks, pending_checks) =
        inspect_checks(&check_runs, &statuses, since.as_deref(), &ignored);

    let mut blocking_reasons = Vec::new();
    let mut human_reasons = Vec::new();

    if pr.state != "open" {
        blocking_reasons.push(format!("PR is {}, not open", pr.state));
    }
    if !pr.targets_trunk() {
        blocking_reasons.push(format!(
            "PR targets {:?}, not the default branch",
            pr.base.name
        ));
    }

    let candidate_tree = match pr.merge_commit_sha.as_deref() {
        Some(merge_sha) => Some(forge.tree(&full, merge_sha)?),
        None => {
            blocking_reasons.push(
                "PR has no mergeable candidate tree (merge conflict or pending mergeability)"
                    .into(),
            );
            None
        }
    };

    if !failing_checks.is_empty() {
        blocking_reasons.push(format!("failing checks: {}", failing_checks.join(", ")));
    }
    if !pending_checks.is_empty() {
        blocking_reasons.push(format!("pending checks: {}", pending_checks.join(", ")));
    }

    let mut positive = Vec::new();
    let mut negative = Vec::new();
    let mut head_tree: Option<String> = None;

    for run in &check_runs {
        if ignored.contains(run.name.as_str()) {
            continue;
        }
        if !after_retarget(run.started_at.as_deref(), since.as_deref()) {
            continue;
        }
        if run.status != "completed" {
            continue;
        }

        if let Some(text) = service::carried(run) {
            if is_service_negative(text) {
                let subject = Subject::Negative {
                    base: base.as_str(),
                    head: head.as_str(),
                };
                if let Ok(a) = attest::attested(forge, source, repo, subject, run, trust)?
                    && matches!(a.result, Outcome::Fail | Outcome::None)
                {
                    negative.push(VerifiedEvidence {
                        check: run.name.clone(),
                        run_id: run.id,
                        result: a.result.as_str().to_owned(),
                        url: run.html_url.clone(),
                    });
                }
            } else if run.conclusion.as_deref() == Some("success") {
                let tree = match &head_tree {
                    Some(t) => t,
                    None => head_tree.insert(forge.tree(&full, head.as_str())?),
                };
                let subject = Subject::Commit {
                    commit: head.as_str(),
                    tree,
                    definition: None,
                };
                if let Ok(a) = attest::attested(forge, source, repo, subject, run, trust)?
                    && a.result == Outcome::Pass
                {
                    positive.push(VerifiedEvidence {
                        check: run.name.clone(),
                        run_id: run.id,
                        result: a.result.as_str().to_owned(),
                        url: run.html_url.clone(),
                    });
                }
            }
            continue;
        }

        if !run.by_actions()
            || run.conclusion.as_deref() != Some("success")
            || trust.signers.is_empty()
        {
            continue;
        }

        // First try verifying as a PR revision positive gate bound to the exact
        // candidate merge tree; if that doesn't match, try as a negative run.
        let mut matched_positive = false;
        if let Some(tree) = candidate_tree.as_deref() {
            let subject = Subject::Revision {
                base: base.as_str(),
                head: head.as_str(),
                tree,
            };
            if let Ok(a) = attest::attested(forge, source, repo, subject, run, trust)?
                && a.result == Outcome::Pass
                && attest::skipped(&a.attest).is_ok_and(|s| s.is_empty())
            {
                positive.push(VerifiedEvidence {
                    check: run.name.clone(),
                    run_id: run.id,
                    result: a.result.as_str().to_owned(),
                    url: run.html_url.clone(),
                });
                matched_positive = true;
            }
        }
        if !matched_positive {
            let subject = Subject::Negative {
                base: base.as_str(),
                head: head.as_str(),
            };
            if let Ok(a) = attest::attested(forge, source, repo, subject, run, trust)?
                && matches!(a.result, Outcome::Fail | Outcome::None)
            {
                negative.push(VerifiedEvidence {
                    check: run.name.clone(),
                    run_id: run.id,
                    result: a.result.as_str().to_owned(),
                    url: run.html_url.clone(),
                });
            }
        }
    }

    // Non-docs changes always require cryptographically verified CI evidence
    // for the exact candidate tree, and (by default) an attested negative proof.
    if !classified.docs {
        if positive.is_empty() {
            if fork {
                blocking_reasons.push(
                    "fork PR has no attested CI evidence for the candidate tree (forks receive no OIDC token)".into(),
                );
            } else {
                blocking_reasons
                    .push("missing attested CI gate evidence for the exact candidate tree".into());
            }
        }
        if options.require_negative && negative.is_empty() {
            blocking_reasons.push(
                "missing attested negative-run proof (`fail` or `none`) for this revision".into(),
            );
        }
    }

    let approvals = valid_human_approvals(&pr, &reviews, since.as_deref());
    if needs_human_approval && approvals.is_empty() {
        let why = if classified.class == Class::R2 {
            match &classified.because {
                Some(b) => format!("class R2 ({b}) requires non-author human approval on head"),
                None => "class R2 requires non-author human approval on head".into(),
            }
        } else {
            "label `review` requires non-author human approval on head".into()
        };
        human_reasons.push(why);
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
        revision: revision.to_string(),
        merge_commit: pr.merge_commit_sha,
        candidate_tree,
        policy_digest: policy.digest().to_owned(),
        classified,
        fork,
        verdict,
        positive,
        negative,
        approvals,
        failing_checks,
        pending_checks,
        reasons,
    })
}

fn parse_commit(sha: &str) -> Result<CommitId, GateError> {
    sha.parse()
        .map_err(|e: conary_core::ParseIdError| GateError::InvalidCommit(e.to_string()))
}

fn after_retarget(at: Option<&str>, since: Option<&str>) -> bool {
    since.is_none_or(|s| at.is_some_and(|t| t >= s))
}

/// Collect current raise labels plus any raise label ever added in the PR's
/// immutable timeline so removing `r2` or `review` can never downgrade it.
fn monotonic_raises(pr: &PullRequest, timeline: &[Event]) -> Vec<String> {
    let timeline_labels = timeline.iter().filter_map(|e| {
        (e.event.as_deref() == Some("labeled"))
            .then_some(e.label.as_ref())
            .flatten()
            .map(|l| l.name.as_str())
    });
    raises(
        pr.labels
            .iter()
            .map(|l| l.name.as_str())
            .chain(timeline_labels),
    )
}

/// Inspect latest check run per check name and latest commit status per context
/// after the last retarget, returning `(failing, pending)`.
fn inspect_checks(
    check_runs: &[CheckRun],
    statuses: &[Status],
    since: Option<&str>,
    ignored: &BTreeSet<&str>,
) -> (Vec<String>, Vec<String>) {
    let mut latest_runs: BTreeMap<&str, &CheckRun> = BTreeMap::new();
    for run in check_runs {
        if ignored.contains(run.name.as_str()) {
            continue;
        }
        if !after_retarget(run.started_at.as_deref(), since) {
            continue;
        }
        latest_runs
            .entry(run.name.as_str())
            .and_modify(|prev| {
                if run.id > prev.id {
                    *prev = run;
                }
            })
            .or_insert(run);
    }

    let mut latest_statuses: BTreeMap<&str, &Status> = BTreeMap::new();
    for st in statuses {
        if ignored.contains(st.context.as_str()) {
            continue;
        }
        if !after_retarget(st.created_at.as_deref(), since) {
            continue;
        }
        latest_statuses
            .entry(st.context.as_str())
            .and_modify(|prev| {
                if st.created_at >= prev.created_at {
                    *prev = st;
                }
            })
            .or_insert(st);
    }

    let mut failing = Vec::new();
    let mut pending = Vec::new();

    for (name, run) in latest_runs {
        if run.status != "completed" {
            pending.push(name.to_owned());
            continue;
        }
        match run.conclusion.as_deref() {
            Some("success" | "neutral" | "skipped") => {}
            Some(other) => failing.push(format!("{name} ({other})")),
            None => pending.push(name.to_owned()),
        }
    }

    for (context, st) in latest_statuses {
        match st.state.as_str() {
            "success" => {}
            "pending" => pending.push(context.to_owned()),
            other => failing.push(format!("{context} ({other})")),
        }
    }

    (failing, pending)
}

/// Non-author human approvals bound to the exact candidate `head`.
///
/// Only human accounts (`type == "User"`) distinct from the PR author count.
/// For each reviewer, only their latest decisive review (`APPROVED`,
/// `CHANGES_REQUESTED`, or `DISMISSED`) counts: a later `CHANGES_REQUESTED` or
/// `DISMISSED` revokes an earlier approval, and an approval on an older commit
/// is invalidated by any new push.
fn valid_human_approvals(
    pr: &PullRequest,
    reviews: &[Review],
    since: Option<&str>,
) -> Vec<Approval> {
    let mut latest_by_user: BTreeMap<u64, &Review> = BTreeMap::new();
    for review in reviews {
        let Some(user) = review.user.as_ref() else {
            continue;
        };
        if user.kind != "User" || user.id == pr.user.id {
            continue;
        }
        let Some(state) = review.state.as_deref() else {
            continue;
        };
        if !matches!(state, "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED") {
            continue;
        }
        if !after_retarget(review.submitted_at.as_deref(), since) {
            continue;
        }
        latest_by_user
            .entry(user.id)
            .and_modify(|prev| {
                let newer = match (review.submitted_at.as_deref(), prev.submitted_at.as_deref()) {
                    (Some(a), Some(b)) => a > b || (a == b && review.id > prev.id),
                    (Some(_), None) => true,
                    (None, Some(_)) => false,
                    (None, None) => review.id > prev.id,
                };
                if newer {
                    *prev = review;
                }
            })
            .or_insert(review);
    }

    latest_by_user
        .into_values()
        .filter_map(|r| {
            if r.state.as_deref() != Some("APPROVED") {
                return None;
            }
            let commit_id = r.commit_id.as_deref()?;
            if commit_id != pr.head.sha {
                return None;
            }
            let user = r.user.as_ref()?;
            Some(Approval {
                login: user.login.clone(),
                id: user.id,
                commit_id: commit_id.to_owned(),
                submitted_at: r.submitted_at.clone(),
            })
        })
        .collect()
}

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

#[cfg(test)]
mod tests;
