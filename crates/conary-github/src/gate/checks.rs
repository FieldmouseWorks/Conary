//! Check-run, commit-status, review-approval, and Markdown helpers for the
//! stateless PR merge gate.

use std::collections::{BTreeMap, BTreeSet};

use conary_core::policy::raises;

use crate::account::Accounts;
use crate::api::{CheckRun, Event, PullRequest, Review, Status};
use crate::attest::service;

use super::{Approval, Decision, Verdict, VerifiedEvidence};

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

fn non_blank(ts: Option<&str>) -> Option<&str> {
    ts.map(str::trim).filter(|t| !t.is_empty())
}

/// Strictly greater than `since` so ambiguous same-second timestamps on
/// GitHub's 1-second-granularity API never count as positive evidence or
/// approvals after a retarget.
pub(super) fn strictly_after_retarget(at: Option<&str>, since: Option<&str>) -> bool {
    let at = non_blank(at);
    non_blank(since).is_none_or(|s| at.is_some_and(|t| t > s))
}

/// Strictly before `since`: only events strictly before a retarget are
/// discarded as obsolete; same-second ambiguous failures still block while
/// same-second passes cannot count as evidence.
fn strictly_before_retarget(at: Option<&str>, since: Option<&str>) -> bool {
    let at = non_blank(at);
    non_blank(since).is_some_and(|s| at.is_some_and(|t| t < s))
}

/// Return true if the timeline contains any `base_ref_changed` retarget event
/// whose timestamp is missing or blank (making post-retarget chronology
/// impossible to verify).
pub(super) fn has_undated_retarget(timeline: &[Event]) -> bool {
    timeline.iter().any(|e| {
        e.event.as_deref() == Some("base_ref_changed")
            && e.created_at.as_deref().is_none_or(|t| t.trim().is_empty())
    })
}

/// Collect current raise labels plus any raise label ever added in the PR's
/// immutable timeline so removing `r2` or `review` can never downgrade it.
pub(super) fn monotonic_raises(pr: &PullRequest, timeline: &[Event]) -> Vec<String> {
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
pub(super) enum SuiteKey {
    /// Runs belonging to a known GitHub check suite: reruns in the same suite
    /// supersede earlier runs of the same job.
    Suite(u64),
    /// Runs lacking check-suite metadata never collapse onto one another.
    Run(u64),
}

pub(super) type RunKey<'a> = (String, SuiteKey, &'a str);

/// Select the authoritative latest check run per `(producer_app_slug,
/// suite_key, name)`.
///
/// Keying by producer app and check suite (falling back to individual run ID
/// when suite metadata is absent) prevents one app, independent workflow suite,
/// or suite-less check from masking a failure from another with the same name.
pub(super) fn select_latest_runs<'a>(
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
pub(super) fn inspect_latest(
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
                let replace = match (
                    non_blank(st.created_at.as_deref()),
                    non_blank(prev.created_at.as_deref()),
                ) {
                    (Some(a), Some(b)) => a > b,
                    // When either status lacks a non-blank timestamp,
                    // chronology is ambiguous: preserve a blocking status and
                    // never let a dated `"success"` overwrite an undated
                    // failure/pending entry from GitHub's newest-first list.
                    _ => prev.state == "success" && st.state != "success",
                };
                if replace {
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
/// `head` AND a single structured candidate/trunk directive in the review body.
///
/// Only human accounts (`type == "User"`) explicitly listed in `authorized`
/// (matched by numeric ID) and distinct from the PR author count. For each
/// reviewer, only their latest decisive review (`APPROVED`,
/// `CHANGES_REQUESTED`, or `DISMISSED`) strictly after the last retarget
/// counts, and its body must contain a single unambiguous `conary-approve:`
/// line naming the live `trunk` SHA or exact candidate `merge_commit` SHA.
pub(super) fn valid_authorized_approvals(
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
    // Collect all qualifying reviews per authorized reviewer so ordering can
    // never cause an undated or same-second-ID-less revocation to be dropped
    // by a preceding or succeeding review.
    let mut by_user: BTreeMap<u64, Vec<&Review>> = BTreeMap::new();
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
        if state == "APPROVED" {
            if non_blank(review.submitted_at.as_deref()).is_none()
                || !strictly_after_retarget(review.submitted_at.as_deref(), since)
            {
                continue;
            }
        } else if non_blank(review.submitted_at.as_deref()).is_some()
            && strictly_before_retarget(review.submitted_at.as_deref(), since)
        {
            continue;
        }
        by_user.entry(user.id).or_default().push(review);
    }

    by_user
        .into_values()
        .filter_map(|user_reviews| {
            // Any undated/blank revocation permanently disqualifies this
            // reviewer's approvals regardless of order or review IDs.
            if user_reviews.iter().any(|r| {
                r.state.as_deref() != Some("APPROVED")
                    && non_blank(r.submitted_at.as_deref()).is_none()
            }) {
                return None;
            }
            let max_ts = user_reviews
                .iter()
                .filter_map(|r| non_blank(r.submitted_at.as_deref()))
                .max()?;
            let at_max: Vec<&Review> = user_reviews
                .into_iter()
                .filter(|r| non_blank(r.submitted_at.as_deref()) == Some(max_ts))
                .collect();

            // At the latest timestamp, any revocation with a missing ID has
            // unverifiable ordering and fails closed.
            let revocations: Vec<&Review> = at_max
                .iter()
                .copied()
                .filter(|r| r.state.as_deref() != Some("APPROVED"))
                .collect();
            if revocations.iter().any(|r| r.id.is_none()) {
                return None;
            }
            let max_rev_id = revocations.iter().filter_map(|r| r.id).max();

            let approvals: Vec<&Review> = at_max
                .into_iter()
                .filter(|r| r.state.as_deref() == Some("APPROVED"))
                .collect();
            // Pick the highest-ID approval at `max_ts`. If any revocation also
            // occurred at `max_ts`, the approval MUST have a present ID
            // strictly greater than `max_rev_id`.
            let r = if let Some(rev_id) = max_rev_id {
                approvals
                    .into_iter()
                    .filter(|r| r.id.is_some_and(|id| id > rev_id))
                    .max_by_key(|r| r.id)?
            } else {
                approvals.into_iter().max_by_key(|r| r.id)?
            };
            let commit_id = r.commit_id.as_deref()?;
            if commit_id != pr.head.sha {
                return None;
            }
            let trunk_bound = r
                .body
                .as_deref()
                .is_some_and(|b| approved_candidate_binding(b, trunk, merge_commit));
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

/// Parse an unambiguous, standalone candidate-binding directive in a human
/// review body.
///
/// To prevent prose ambiguity (e.g. "Approved only on OLD_TRUNK, not on BASE"),
/// the review body must contain **exactly one** line mentioning
/// `conary-approve:` (case-insensitively), and that standalone trimmed line
/// must match either `conary-approve: trunk=<40-hex>` (matching live `trunk`)
/// or `conary-approve: candidate=<40-hex>` (matching exact `merge_commit`).
pub(super) fn approved_candidate_binding(
    body: &str,
    trunk: &str,
    merge_commit: Option<&str>,
) -> bool {
    let mut directives = body
        .lines()
        .map(str::trim)
        .filter(|line| line.to_ascii_lowercase().contains("conary-approve:"));
    let Some(line) = directives.next() else {
        return false;
    };
    if directives.next().is_some() {
        return false;
    }
    let Some(rest) = line.strip_prefix("conary-approve:") else {
        return false;
    };
    let rest = rest.trim();
    if let Some(sha) = rest.strip_prefix("trunk=") {
        sha == trunk && is_hex_sha(sha)
    } else if let Some(sha) = rest.strip_prefix("candidate=") {
        merge_commit == Some(sha) && is_hex_sha(sha)
    } else {
        false
    }
}

fn is_hex_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn is_service_negative(text: &str) -> bool {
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
