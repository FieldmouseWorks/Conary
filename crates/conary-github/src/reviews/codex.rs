//! Built-in reviewer adapter for the ChatGPT Codex Connector GitHub App:
//! its summary comment (`codex-review-state:v1`) and its findings review
//! receipt (`**Reviewed commit:**`).

use std::sync::LazyLock;

use super::{ReviewerAdapter, Said, Verdict, Word, timestamp};
use crate::api::{ApiError, Comment, Review as GithubReview, User};

/// The check name recorded in the ledger for this adapter's verdicts.
pub(crate) const NAME: &str = "codex";

/// The summary comment's state for one kind of review.
#[derive(serde::Deserialize)]
struct State {
    commit_sha: Option<String>,
    status: Option<String>,
    has_any_findings: Option<bool>,
}

static STATE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?s)<!-- codex-review-state:v1 (\{.*?\}) -->").expect("pattern")
});
static RECEIPT: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"Reviewed commit:\*\*\s*`([0-9a-f]{7,40})`").expect("pattern")
});

/// Built-in adapter for the ChatGPT Codex Connector GitHub App.
pub(crate) struct CodexAdapter;

impl<'a> ReviewerAdapter<'a> for CodexAdapter {
    fn check_name(&self) -> &'a str {
        NAME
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
            let Some(m) = STATE.captures(body) else {
                continue;
            };
            let Ok(mut all) = serde_json::from_str::<serde_json::Value>(&m[1]) else {
                continue;
            };
            // A summary with no code review in it says nothing of one.
            let code = all["code_review"].take();
            if code.is_null() {
                continue;
            }
            let Ok(code) = serde_json::from_value::<State>(code) else {
                continue;
            };
            let Some(sha) = code.commit_sha.filter(|s| !s.is_empty()) else {
                continue;
            };
            if sha != head {
                continue;
            }
            let verdict = match (code.status.as_deref(), code.has_any_findings) {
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
            let Some(read) = RECEIPT.captures(body) else {
                continue;
            };
            // A receipt names only a prefix of the commit, so it counts only on
            // the commit the review is on: findings there, never clean.
            if r.commit_id.as_deref() == Some(head) && head.starts_with(&read[1]) {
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
    use crate::reviews::ReviewAdapter;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const CONNECTOR: &str = "chatgpt-codex-connector[bot]";

    fn authors() -> crate::account::Accounts {
        [crate::sim::account(CONNECTOR)].into()
    }

    fn by(login: &str) -> Option<User> {
        Some(User {
            login: login.into(),
            id: crate::sim::id(login),
            kind: "Bot".into(),
        })
    }

    fn summary(of: &str, status: &str, findings: Option<bool>, at: &str) -> Comment {
        let state = serde_json::json!({
            "code_review": {"commit_sha": of, "has_any_findings": findings, "has_unresolved_findings": findings, "status": status},
            "security_review": {"commit_sha": null, "has_any_findings": null, "has_unresolved_findings": null, "status": null},
        });
        Comment {
            user: by(CONNECTOR),
            body: Some(format!(
                "<!-- codex-pull-request-review-summary -->\n<!-- codex-review-state:v1 {state} -->\n\n## Codex Review Summary"
            )),
            created_at: Some(at.into()),
            updated_at: Some(at.into()),
            html_url: None,
        }
    }

    fn receipt(on: &str, named: &str, at: &str) -> GithubReview {
        GithubReview {
            id: Some(1),
            state: Some("COMMENTED".into()),
            user: by(CONNECTOR),
            body: Some(format!(
                "<!-- codex-review-receipt:v1 -->\n\n### Codex Review\n\n**Reviewed commit:** `{named}`\n"
            )),
            commit_id: Some(on.into()),
            html_url: None,
            submitted_at: Some(at.into()),
        }
    }

    fn latest(
        head: &str,
        reviews: &[GithubReview],
        comments: &[Comment],
    ) -> Option<(Verdict, u64)> {
        let words = ReviewAdapter::Codex
            .words(head, reviews, comments, &authors())
            .unwrap()
            .words;
        words
            .into_iter()
            .max_by_key(|w| w.at)
            .map(|w| (w.verdict, w.at))
    }

    #[test]
    fn a_summary_says_running_clean_or_findings_of_its_commit_only() {
        const T: &str = "2026-11-18T00:00:00Z";
        assert_eq!(latest(HEAD, &[], &[]), None);
        for (status, findings, verdict) in [
            ("completed", Some(false), Verdict::Clean),
            ("completed", Some(true), Verdict::Findings),
            ("running", None, Verdict::Running),
        ] {
            assert_eq!(
                latest(HEAD, &[], &[summary(HEAD, status, findings, T)]).map(|(v, _)| v),
                Some(verdict)
            );
        }
        for (status, findings) in [
            ("completed", None),
            ("failed", None),
            ("skipped", None),
            ("cancelled", None),
            ("queued-somehow", Some(false)),
        ] {
            assert_eq!(
                latest(HEAD, &[], &[summary(HEAD, status, findings, T)]),
                None,
                "{status}"
            );
        }
        assert_eq!(
            latest(HEAD, &[], &[summary(OLD, "completed", Some(false), T)]),
            None
        );
    }

    #[test]
    fn a_receipt_is_findings_only_on_its_own_commit() {
        const T: &str = "2026-11-18T00:00:00Z";
        assert_eq!(
            latest(HEAD, &[receipt(HEAD, &HEAD[..10], T)], &[]).map(|(v, _)| v),
            Some(Verdict::Findings)
        );
        assert_eq!(latest(HEAD, &[receipt(HEAD, &OLD[..10], T)], &[]), None);
        assert_eq!(latest(HEAD, &[receipt(OLD, &OLD[..10], T)], &[]), None);
    }

    #[test]
    fn the_newest_word_on_the_head_wins() {
        let findings = receipt(HEAD, &HEAD[..10], "2026-11-18T00:00:00Z");
        let clean = summary(HEAD, "completed", Some(false), "2026-11-18T01:00:00Z");
        assert_eq!(
            latest(HEAD, &[findings], &[clean]).map(|(v, _)| v),
            Some(Verdict::Clean)
        );
        let findings = receipt(HEAD, &HEAD[..10], "2026-11-18T02:00:00Z");
        let clean = summary(HEAD, "completed", Some(false), "2026-11-18T01:00:00Z");
        assert_eq!(
            latest(HEAD, &[findings], &[clean]).map(|(v, _)| v),
            Some(Verdict::Findings)
        );
        let findings = receipt(HEAD, &HEAD[..10], "2026-11-18T00:00:00Z");
        let none = summary(HEAD, "completed", None, "2026-11-18T01:00:00Z");
        assert_eq!(
            latest(HEAD, &[findings], &[none]).map(|(v, _)| v),
            Some(Verdict::Findings)
        );
    }

    /// What the connector posted on two PRs, as GitHub's REST API gave it.
    #[test]
    fn reads_the_connectors_posts_as_github_gives_them() {
        let comments: Vec<Comment> =
            serde_json::from_str(include_str!("remi-1409-comments.json")).unwrap();
        let clean = latest("34131866953a65cf56c0c2d01f5329959b4e338d", &[], &comments).unwrap();
        assert_eq!(
            clean,
            (Verdict::Clean, timestamp("2026-11-19T03:52:54Z").unwrap())
        );

        let reviews: Vec<GithubReview> =
            serde_json::from_str(include_str!("burrow-1217-reviews.json")).unwrap();
        let findings = latest("3fcbe7a9347244680d1271ed8f7d5ea797247bcc", &reviews, &[]).unwrap();
        assert_eq!(findings.0, Verdict::Findings);
        assert_eq!(
            latest("ed80c8841e88fb8848f117a3036f0fd4fc4b38ea", &reviews, &[]),
            None
        );
    }
}
