//! Vendor-neutral marker-based GitHub reviewer adapter, used by both Conary's
//! default `"conary"` protocol and `"custom"` configured marker adapters:
//!
//! - Summary comment: `<!-- <state_marker> {"commit_sha":"...","status":"running"|"completed","has_any_findings":true|false|null} -->`
//! - Findings review receipt: `<!-- <receipt_marker> {"commit_sha":"..."} -->`

use super::{ReviewerAdapter, Said, Verdict, Word, timestamp};
use crate::api::{ApiError, Comment, Review as GithubReview, User};

/// Default vendor-neutral check name recorded in the ledger.
pub(crate) const CONARY_NAME: &str = "conary";
/// Default vendor-neutral summary comment marker.
pub(crate) const CONARY_STATE_MARKER: &str = "conary-review-state:v1";
/// Default vendor-neutral review receipt marker.
pub(crate) const CONARY_RECEIPT_MARKER: &str = "conary-review-receipt:v1";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkerState {
    commit_sha: Option<String>,
    status: Option<String>,
    has_any_findings: Option<bool>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    commit_sha: String,
}

/// Marker-based reviewer protocol parameterized by check name, summary state
/// marker name, and findings receipt marker name.
pub(crate) struct MarkerAdapter<'a> {
    pub check_name: &'a str,
    pub state_marker: &'a str,
    pub receipt_marker: &'a str,
}

impl MarkerAdapter<'static> {
    pub(crate) const fn conary() -> Self {
        Self {
            check_name: CONARY_NAME,
            state_marker: CONARY_STATE_MARKER,
            receipt_marker: CONARY_RECEIPT_MARKER,
        }
    }
}

/// Extract the payload inside `<!-- <marker> <payload> -->`, without regex
/// compilation on configured marker names.
fn extract_marker<'a>(body: &'a str, marker: &str) -> Option<&'a str> {
    let prefix = format!("<!-- {marker} ");
    let start = body.find(&prefix)? + prefix.len();
    let rest = &body[start..];
    let end = rest.find(" -->")?;
    Some(rest[..end].trim())
}

impl<'a> ReviewerAdapter<'a> for MarkerAdapter<'a> {
    fn check_name(&self) -> &'a str {
        self.check_name
    }

    fn words<'b>(
        &self,
        head: &str,
        records: &'b [GithubReview],
        comments: &'b [Comment],
        authors: &crate::account::Accounts,
    ) -> Result<Said<'b>, ApiError> {
        let theirs = |user: Option<&User>| authors.has(user);
        let when = |t: Option<&str>| match t {
            None | Some("") => Ok(0),
            Some(t) => timestamp(t),
        };
        let mut said = Vec::new();
        for c in comments {
            if !theirs(c.user.as_ref()) {
                continue;
            }
            let Some(body) = c.body.as_deref() else {
                continue;
            };
            let Some(payload) = extract_marker(body, self.state_marker) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
                continue;
            };
            let Ok(state) = serde_json::from_value::<MarkerState>(value) else {
                continue;
            };
            let Some(sha) = state.commit_sha.filter(|s| !s.is_empty()) else {
                continue;
            };
            if sha != head {
                continue;
            }
            let verdict = match (state.status.as_deref(), state.has_any_findings) {
                (Some("completed"), Some(false)) => Verdict::Clean,
                (Some("completed"), Some(true)) => Verdict::Findings,
                (Some("running"), _) => Verdict::Running,
                // Ended with no word on findings or unknown status: says nothing.
                _ => continue,
            };
            said.push(Word {
                verdict,
                at: when(c.updated_at.as_deref())?,
                url: c.html_url.as_deref(),
            });
        }
        for r in records {
            if !theirs(r.user.as_ref()) {
                continue;
            }
            let Some(body) = r.body.as_deref() else {
                continue;
            };
            let Some(payload) = extract_marker(body, self.receipt_marker) else {
                continue;
            };
            let Ok(receipt) = serde_json::from_str::<Receipt>(payload) else {
                continue;
            };
            if receipt.commit_sha == head && r.commit_id.as_deref() == Some(head) {
                said.push(Word {
                    verdict: Verdict::Findings,
                    at: when(r.submitted_at.as_deref())?,
                    url: r.html_url.as_deref(),
                });
            }
        }
        Ok(Said { words: said })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reviews::{CustomReviewAdapter, ReviewAdapter};

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const BOT: &str = "acme-reviewer[bot]";

    fn authors() -> crate::account::Accounts {
        [crate::sim::account(BOT)].into()
    }

    fn by(login: &str) -> Option<User> {
        Some(User {
            login: login.into(),
            id: crate::sim::id(login),
            kind: "Bot".into(),
        })
    }

    fn summary(marker: &str, of: &str, status: &str, findings: Option<bool>, at: &str) -> Comment {
        let state = serde_json::json!({
            "commit_sha": of,
            "status": status,
            "has_any_findings": findings,
        });
        Comment {
            user: by(BOT),
            body: Some(format!("<!-- {marker} {state} -->\n\nReview Summary")),
            created_at: Some(at.into()),
            updated_at: Some(at.into()),
            html_url: None,
        }
    }

    fn receipt(marker: &str, on: &str, named: &str, at: &str) -> GithubReview {
        let payload = serde_json::json!({"commit_sha": named});
        GithubReview {
            id: Some(1),
            state: Some("COMMENTED".into()),
            user: by(BOT),
            body: Some(format!("<!-- {marker} {payload} -->\n\nFindings.")),
            commit_id: Some(on.into()),
            html_url: None,
            submitted_at: Some(at.into()),
        }
    }

    fn latest(
        adapter: &ReviewAdapter,
        reviews: &[GithubReview],
        comments: &[Comment],
    ) -> Option<Verdict> {
        adapter
            .words(HEAD, reviews, comments, &authors())
            .unwrap()
            .words
            .into_iter()
            .max_by_key(|w| w.at)
            .map(|w| w.verdict)
    }

    #[test]
    fn conary_adapter_reads_neutral_marks_and_ignores_codex_marks() {
        const T: &str = "2026-11-18T00:00:00Z";
        let adapter = ReviewAdapter::Conary;
        assert_eq!(adapter.check_name(), "conary");

        // Codex summary comment and receipt are ignored under default Conary adapter.
        let codex_state = serde_json::json!({
            "code_review": {"commit_sha": HEAD, "status": "completed", "has_any_findings": false}
        });
        let codex_comment = Comment {
            user: by(BOT),
            body: Some(format!("<!-- codex-review-state:v1 {codex_state} -->")),
            created_at: Some(T.into()),
            updated_at: Some(T.into()),
            html_url: None,
        };
        let codex_review = GithubReview {
            id: Some(1),
            state: Some("COMMENTED".into()),
            user: by(BOT),
            body: Some(format!(
                "<!-- codex-review-receipt:v1 -->\n**Reviewed commit:** `{}`",
                &HEAD[..10]
            )),
            commit_id: Some(HEAD.into()),
            html_url: None,
            submitted_at: Some(T.into()),
        };
        assert_eq!(latest(&adapter, &[codex_review], &[codex_comment]), None);

        // Conary neutral marks are read accurately.
        for (status, findings, expected) in [
            ("completed", Some(false), Some(Verdict::Clean)),
            ("completed", Some(true), Some(Verdict::Findings)),
            ("running", None, Some(Verdict::Running)),
            ("completed", None, None),
            ("failed", None, None),
        ] {
            assert_eq!(
                latest(
                    &adapter,
                    &[],
                    &[summary(CONARY_STATE_MARKER, HEAD, status, findings, T)],
                ),
                expected,
                "{status}"
            );
        }

        // Receipt is Findings only when commit_id and commit_sha match head.
        assert_eq!(
            latest(
                &adapter,
                &[
                    receipt(CONARY_RECEIPT_MARKER, OLD, OLD, T),
                    receipt(CONARY_RECEIPT_MARKER, HEAD, HEAD, "2026-11-18T01:00:00Z"),
                ],
                &[],
            ),
            Some(Verdict::Findings)
        );
        assert_eq!(
            latest(
                &adapter,
                &[receipt(CONARY_RECEIPT_MARKER, OLD, OLD, T)],
                &[]
            ),
            None
        );
    }

    #[test]
    fn custom_adapter_reads_only_its_configured_markers() {
        const T: &str = "2026-11-18T00:00:00Z";
        let adapter = ReviewAdapter::Custom(CustomReviewAdapter {
            check_name: "acme".into(),
            ask_comment: Some("@acme review".into()),
            state_marker: "acme-review-state:v1".into(),
            receipt_marker: "acme-review-receipt:v1".into(),
        });
        assert_eq!(
            latest(
                &adapter,
                &[receipt(CONARY_RECEIPT_MARKER, HEAD, HEAD, T)],
                &[summary(
                    CONARY_STATE_MARKER,
                    HEAD,
                    "completed",
                    Some(false),
                    T,
                )],
            ),
            None
        );
        assert_eq!(
            latest(
                &adapter,
                &[receipt("acme-review-receipt:v1", HEAD, HEAD, T)],
                &[summary(
                    "acme-review-state:v1",
                    HEAD,
                    "completed",
                    Some(false),
                    "2026-11-18T01:00:00Z",
                )],
            ),
            Some(Verdict::Clean)
        );
    }
}
