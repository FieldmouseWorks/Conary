//! Stateless PR merge gate (`docs/CANON.md`): evaluates a pull request's risk
//! class, monotonic label raises (from immutable GitHub timeline history),
//! live trunk & ordered candidate merge-parent binding, attested exact-tree CI
//! and negative-run evidence, and authorized non-author human approvals plus
//! candidate-bound judgments for `R2` changes—without requiring a local ledger.

use std::collections::{BTreeMap, BTreeSet};

use conary_core::op::{Outcome, Repo};
use conary_core::policy::{Class, Classified, Policy, REVIEW_LABEL, raises};
use conary_core::{CommitId, RevisionId};
use serde::{Deserialize, Serialize};

use crate::account::Accounts;
use crate::api::{ApiError, CheckRun, Event, PullRequest, Review, Source, Status};
use crate::attest::{self, Subject, Trust, Verify, service};
use crate::ingest;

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

impl Decision {
    /// Render a concise Markdown summary suitable for a GitHub PR comment or
    /// Actions step summary, with externally supplied fields escaped.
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
            class_note.push_str(&format!(" — {}", md_code(because)));
        }
        let tree = self
            .candidate_tree
            .as_deref()
            .map(|t| md_code(&t[..t.len().min(12)]))
            .unwrap_or_else(|| "none".into());
        let pos = format_evidence_list(&self.positive);
        let neg = format_evidence_list(&self.negative);
        let approvals = if self.approvals.is_empty() {
            "none".into()
        } else {
            self.approvals
                .iter()
                .map(|a| md_code(&format!("{} ({})", a.login, a.id)))
                .collect::<Vec<_>>()
                .join(", ")
        };

        let mut out = String::new();
        out.push_str(&format!("### Conary Gate: **{badge}**\n\n"));
        out.push_str("| Field | Value |\n|---|---|\n");
        out.push_str(&format!("| Class | {class_note} |\n"));
        out.push_str(&format!(
            "| Head | {} |\n",
            md_code(&self.head[..self.head.len().min(12)])
        ));
        out.push_str(&format!(
            "| Trunk | {} |\n",
            md_code(&self.trunk[..self.trunk.len().min(12)])
        ));
        out.push_str(&format!("| Candidate Tree | {tree} |\n"));
        out.push_str(&format!("| Attested CI | {pos} |\n"));
        out.push_str(&format!("| Negative Proof | {neg} |\n"));
        if !self.judgments.is_empty() {
            out.push_str(&format!(
                "| Judgments | {} |\n",
                format_evidence_list(&self.judgments)
            ));
        }
        out.push_str(&format!("| Authorized Approvals | {approvals} |\n"));
        if !self.reasons.is_empty() {
            out.push_str("\n**Reasons:**\n");
            for r in &self.reasons {
                out.push_str(&format!("- {}\n", md_text(r)));
            }
        }
        out
    }
}

fn format_evidence_list(list: &[VerifiedEvidence]) -> String {
    if list.is_empty() {
        "missing".into()
    } else {
        list.iter()
            .map(|e| format!("{} ({})", md_code(&e.check), md_text(&e.result)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Escape inline text for Markdown table cells and bullets so externally
/// supplied check names, paths, and reasons render strictly as literal text.
fn md_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\r' | '\n' => out.push(' '),
            '\\' | '|' | '`' | '[' | ']' | '(' | ')' | '<' | '>' | '!' | '*' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            '@' => {
                out.push('@');
                out.push('\u{200b}');
            }
            _ => out.push(ch),
        }
    }
    out
}

fn md_code(s: &str) -> String {
    let clean = s
        .replace(['\r', '\n'], " ")
        .replace('|', "\\|")
        .replace('`', "'")
        .replace('@', "@\u{200b}");
    format!("`{clean}`")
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

    let files = source.files(&full, base.as_str(), head.as_str())?;
    let timeline = source.timeline(&full, pr_number)?;
    let check_runs = source.check_runs(&full, head.as_str())?;
    let statuses = source.statuses(&full, head.as_str())?;
    let reviews = source.reviews(&full, pr_number)?;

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

    if !failing_checks.is_empty() {
        blocking_reasons.push(format!("failing checks: {}", failing_checks.join(", ")));
    }
    if !pending_checks.is_empty() {
        blocking_reasons.push(format!("pending checks: {}", pending_checks.join(", ")));
    }

    let judgment_set: BTreeSet<&str> = options.judgment_checks.iter().map(String::as_str).collect();

    let mut positive = Vec::new();
    let mut negative = Vec::new();
    let mut judgments = Vec::new();

    // Collect verified evidence EXCLUSIVELY from the authoritative latest run
    // selection, and ONLY when the run started strictly after the last retarget
    // (same-second ambiguous runs may block as failures above, but never count
    // as positive/negative/judgment evidence).
    for run in latest.values() {
        if run.status != "completed"
            || !strictly_after_retarget(run.started_at.as_deref(), since.as_deref())
        {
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
            } else if run.conclusion.as_deref() == Some("success")
                && let (Some(merge_sha), Some(tree)) =
                    (pr.merge_commit_sha.as_deref(), candidate_tree.as_deref())
            {
                let subject = Subject::Commit {
                    commit: merge_sha,
                    tree,
                    definition: None,
                };
                if let Ok(a) = attest::attested(forge, source, repo, subject, run, trust)?
                    && a.result == Outcome::Pass
                {
                    let ev = VerifiedEvidence {
                        check: run.name.clone(),
                        run_id: run.id,
                        result: a.result.as_str().to_owned(),
                        url: run.html_url.clone(),
                    };
                    if judgment_set.contains(run.name.as_str()) {
                        judgments.push(ev);
                    } else {
                        positive.push(ev);
                    }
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
                // For R2, require the GitHub-signed OIDC `sha` claim to match
                // the exact live candidate merge commit (binding trunk + head),
                // preventing tree-equal reuse across trunk moves.
                let trunk_bound = classified.class != Class::R2
                    || attest::token_sha(&a.attest).as_deref() == pr.merge_commit_sha.as_deref();
                if trunk_bound {
                    positive.push(VerifiedEvidence {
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

    // Every change—including documentation and R2—requires exact-tree attested
    // positive CI evidence and a verified negative proof (`fail` or `none`).
    if positive.is_empty() {
        if fork {
            blocking_reasons.push(
                "fork PR has no attested CI evidence for the exact candidate tree (forks receive no OIDC token)".into(),
            );
        } else {
            blocking_reasons
                .push("missing attested CI gate evidence for the exact candidate tree".into());
        }
    }
    if negative.is_empty() {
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
            let passed_judgments: BTreeSet<&str> =
                judgments.iter().map(|j| j.check.as_str()).collect();
            for required in &options.judgment_checks {
                if !passed_judgments.contains(required.as_str()) {
                    blocking_reasons.push(format!(
                        "class R2 missing attested judgment `{required}` for exact candidate tree"
                    ));
                }
            }
        }
    }

    // Bind human approvals for R2/review explicitly to exact `head` AND live
    // `trunk` (or candidate `merge_commit` SHA) in the review body—never
    // relying on commit timestamp heuristics that can be defeated by older
    // commits landing later on trunk.
    let approvals = valid_authorized_approvals(
        &pr,
        &reviews,
        since.as_deref(),
        trunk_id.as_str(),
        pr.merge_commit_sha.as_deref(),
        &options.authorized_approvers,
    );
    if needs_human_approval && approvals.is_empty() {
        let why = if options.authorized_approvers.is_empty() {
            "no authorized human approvers configured (`--approver LOGIN:ID`); refusing R2/review landing".into()
        } else if classified.class == Class::R2 {
            match &classified.because {
                Some(b) => format!(
                    "class R2 ({b}) requires authorized non-author human approval bound to head and live trunk"
                ),
                None => {
                    "class R2 requires authorized non-author human approval bound to head and live trunk".into()
                }
            }
        } else {
            "label `review` requires authorized non-author human approval bound to head and live trunk".into()
        };
        if options.authorized_approvers.is_empty() {
            blocking_reasons.push(why);
        } else {
            human_reasons.push(why);
        }
    }

    // Re-read PR, timeline, and live trunk before issuing a decision to catch
    // any concurrent push, retarget, close, label raise, or trunk movement.
    let pr_after = source.pull(&full, pr_number)?;
    if pr_after.head.sha != pr.head.sha {
        return Err(GateError::Moved {
            pr: pr_number,
            expected: pr.head.sha,
            actual: pr_after.head.sha,
        });
    }
    if pr_after.base.sha != pr.base.sha
        || pr_after.base.name != pr.base.name
        || pr_after.state != pr.state
        || pr_after.merge_commit_sha != pr.merge_commit_sha
    {
        return Err(GateError::Moved {
            pr: pr_number,
            expected: format!(
                "state={} base={}:{} merge={}",
                pr.state,
                pr.base.name,
                pr.base.sha,
                pr.merge_commit_sha.as_deref().unwrap_or("none")
            ),
            actual: format!(
                "state={} base={}:{} merge={}",
                pr_after.state,
                pr_after.base.name,
                pr_after.base.sha,
                pr_after.merge_commit_sha.as_deref().unwrap_or("none")
            ),
        });
    }
    let timeline_after = source.timeline(&full, pr_number)?;
    let raised_after = monotonic_raises(&pr_after, &timeline_after);
    if raised_after != raised {
        return Err(GateError::Moved {
            pr: pr_number,
            expected: format!("raised={raised:?}"),
            actual: format!("raised={raised_after:?}"),
        });
    }
    let since_after = ingest::retargeted(&timeline_after);
    if since_after != since {
        return Err(GateError::Moved {
            pr: pr_number,
            expected: format!("retargeted={since:?}"),
            actual: format!("retargeted={since_after:?}"),
        });
    }
    let trunk_after = forge.branch(&full, &default_branch)?.ok_or_else(|| {
        ApiError::new(format!("{full}: default branch {default_branch:?} missing"))
    })?;
    if trunk_after != trunk {
        return Err(GateError::Moved {
            pr: pr_number,
            expected: trunk,
            actual: trunk_after,
        });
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
        positive,
        negative,
        judgments,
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

/// Strictly greater than `since` so ambiguous same-second timestamps on
/// GitHub's 1-second-granularity API never count as positive evidence or
/// approvals after a retarget.
fn strictly_after_retarget(at: Option<&str>, since: Option<&str>) -> bool {
    since.is_none_or(|s| at.is_some_and(|t| t > s))
}

/// Strictly before `since`: only events strictly before a retarget are
/// discarded as obsolete; same-second ambiguous failures still block while
/// same-second passes cannot count as evidence.
fn strictly_before_retarget(at: Option<&str>, since: Option<&str>) -> bool {
    since.is_some_and(|s| at.is_some_and(|t| t < s))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SuiteKey {
    /// Runs belonging to a known GitHub check suite: reruns in the same suite
    /// supersede earlier runs of the same job.
    Suite(u64),
    /// Runs lacking check-suite metadata never collapse onto one another.
    Run(u64),
}

type RunKey<'a> = (String, SuiteKey, &'a str);

/// Select the authoritative latest check run per `(producer_app_slug,
/// suite_key, name)`.
///
/// Keying by producer app and check suite (falling back to individual run ID
/// when suite metadata is absent) prevents one app, independent workflow suite,
/// or suite-less check from masking a failure from another with the same name.
fn select_latest_runs<'a>(
    check_runs: &'a [CheckRun],
    since: Option<&str>,
    ignored_checks: &BTreeSet<&str>,
) -> BTreeMap<RunKey<'a>, &'a CheckRun> {
    let mut latest: BTreeMap<RunKey<'a>, &'a CheckRun> = BTreeMap::new();
    for run in check_runs {
        if run.by_actions() && ignored_checks.contains(run.name.as_str()) {
            continue;
        }
        if strictly_before_retarget(run.started_at.as_deref(), since) {
            continue;
        }
        let producer = run
            .app
            .as_ref()
            .map(|a| a.slug.to_lowercase())
            .unwrap_or_default();
        let suite = match run.check_suite.as_ref() {
            Some(s) => SuiteKey::Suite(s.id),
            None => SuiteKey::Run(run.id),
        };
        latest
            .entry((producer, suite, run.name.as_str()))
            .and_modify(|prev| {
                if run.id > prev.id {
                    *prev = run;
                }
            })
            .or_insert(run);
    }
    latest
}

/// Inspect authoritative latest check runs and latest commit statuses (newest
/// first on equal timestamps, matching GitHub's `/statuses` ordering).
fn inspect_latest(
    latest_runs: &BTreeMap<RunKey<'_>, &CheckRun>,
    statuses: &[Status],
    since: Option<&str>,
    ignored_statuses: &BTreeSet<&str>,
) -> (Vec<String>, Vec<String>) {
    let mut latest_statuses: BTreeMap<&str, &Status> = BTreeMap::new();
    for st in statuses {
        if ignored_statuses.contains(st.context.as_str()) {
            continue;
        }
        if strictly_before_retarget(st.created_at.as_deref(), since) {
            continue;
        }
        latest_statuses
            .entry(st.context.as_str())
            .and_modify(|prev| {
                if st.created_at > prev.created_at {
                    *prev = st;
                }
            })
            .or_insert(st);
    }

    let mut failing = Vec::new();
    let mut pending = Vec::new();

    for ((producer, _suite, name), run) in latest_runs {
        let label = if producer.is_empty() {
            (*name).to_owned()
        } else {
            format!("{producer}/{name}")
        };
        if run.status != "completed" {
            pending.push(label);
            continue;
        }
        match run.conclusion.as_deref() {
            Some("success" | "neutral" | "skipped") => {}
            Some(other) => failing.push(format!("{label} ({other})")),
            None => pending.push(label),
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

/// Authorized non-author human approvals bound explicitly to exact candidate
/// `head` AND live `trunk` (or candidate `merge_commit` SHA).
///
/// Only human accounts (`type == "User"`) explicitly listed in `authorized`
/// (matched by numeric ID) and distinct from the PR author count. For each
/// reviewer, only their latest decisive review (`APPROVED`,
/// `CHANGES_REQUESTED`, or `DISMISSED`) strictly after the last retarget
/// counts, and its body must explicitly name the live `trunk` SHA or the exact
/// candidate `merge_commit` SHA so approvals never transfer across trunk moves.
fn valid_authorized_approvals(
    pr: &PullRequest,
    reviews: &[Review],
    since: Option<&str>,
    trunk: &str,
    merge_commit: Option<&str>,
    authorized: &Accounts,
) -> Vec<Approval> {
    if authorized.is_empty() {
        return Vec::new();
    }
    let mut latest_by_user: BTreeMap<u64, &Review> = BTreeMap::new();
    for review in reviews {
        let Some(user) = review.user.as_ref() else {
            continue;
        };
        if user.kind != "User" || user.id == pr.user.id || !authorized.has(Some(user)) {
            continue;
        }
        let Some(state) = review.state.as_deref() else {
            continue;
        };
        if !matches!(state, "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED") {
            continue;
        }
        if !strictly_after_retarget(review.submitted_at.as_deref(), since) {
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
            let trunk_bound = r
                .body
                .as_deref()
                .is_some_and(|b| b.contains(trunk) || merge_commit.is_some_and(|m| b.contains(m)));
            if !trunk_bound {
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
