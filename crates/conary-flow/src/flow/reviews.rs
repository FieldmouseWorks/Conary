//! What the reviewer said of a PR's head, read through the configured
//! [`ReviewAdapter`] from what `settings.review_authors` post on the PR.
//!
//! Only posts by the configured review authors count, since anyone can write
//! HTML comment marks. The reviewer's word binds only the commit: a retarget
//! onto another base is another diff, and an edited description is text a
//! review may not have read, so a PR that changed either way at or after its
//! head's push is `changed`, and a judge decides it instead.
mod codex;
mod marker;

use std::collections::BTreeMap;

use conary_core::plugin::Severity;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Reviewer, Settings, Verdict};
use crate::api::{ApiError, Comment, Review as GithubReview};

pub fn fingerprint(body: &str) -> String {
    let quoted = if body.trim().is_empty() {
        "(none)".into()
    } else {
        body.trim()
            .lines()
            .map(|l| format!("> {l}").trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    };
    Sha256::digest(quoted.as_bytes())[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// GitHub's date `text` in Unix seconds, as the REST client reads its
/// answers' dates and the flow reads the ones it keeps.
pub fn timestamp(text: &str) -> Result<u64, ApiError> {
    let t = text
        .parse::<jiff::Timestamp>()
        .map_err(|_| ApiError::new("GitHub returned an invalid timestamp"))?
        .as_second();
    u64::try_from(t).map_err(|_| ApiError::new("GitHub returned a pre-epoch timestamp"))
}

/// When the PR last changed without a push, and when its head was pushed,
/// in Unix seconds, as GitHub dates them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Since {
    /// Its title's or body's last edit.
    pub edited: Option<u64>,
    /// Its last retarget.
    pub retargeted: Option<u64>,
    /// Its head's push, as near as GitHub says: the earliest check suite on
    /// it. None when nothing checks it.
    pub pushed: Option<u64>,
}

impl Since {
    /// Whether it was retargeted or edited at or after its push, or at all
    /// when the push time isn't known.
    pub fn changed(&self) -> bool {
        let since = self.edited.max(self.retargeted).unwrap_or(0);
        since > 0 && self.pushed.is_none_or(|p| since >= p)
    }
}

/// Protocol contract for a GitHub-posting reviewer adapter: how to ask it for
/// a review, how to read its verdicts and rounds from PR reviews and comments,
/// how to parse a finding's severity from a review thread's opening comment,
/// and the check name its word is recorded under in the ledger.
pub(crate) trait ReviewerAdapter<'a> {
    fn check_name(&self) -> &'a str;
    fn ask_comment(&self) -> Option<&'a str>;
    /// The HTML comment marker name an ask comment carries a two-pass
    /// review's round context in ([`super::passes::Context`]), when this
    /// protocol reads one. None: the ask is its comment alone.
    fn ask_marker(&self) -> Option<&'a str> {
        None
    }
    fn words<'b>(
        &self,
        head: &str,
        records: &'b [GithubReview],
        comments: &'b [Comment],
        authors: &crate::account::Accounts,
    ) -> Result<Said<'b>, ApiError>;
    fn severity(&self, body: &str) -> Severity;
}

/// Configuration for a custom marker-based GitHub reviewer adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CustomReviewAdapter {
    /// Check name recorded in the ledger for this reviewer's verdicts.
    #[schemars(extend("x-spender" = false))]
    pub check_name: String,
    /// PR comment body posted to request a review when no `review_ask` door
    /// covers the repository; `null` disables comment triggers.
    #[schemars(extend("x-spender" = false))]
    #[serde(default)]
    pub ask_comment: Option<String>,
    /// HTML comment marker name for summary state payloads (`<!-- <state_marker> {...} -->`).
    #[schemars(extend("x-spender" = false))]
    pub state_marker: String,
    /// HTML comment marker name for review receipt payloads (`<!-- <receipt_marker> {...} -->`).
    #[schemars(extend("x-spender" = false))]
    pub receipt_marker: String,
}

/// Which GitHub-posting reviewer protocol the flow and ledger ingest speak.
/// The default (`conary`) is vendor-neutral; `codex` selects the built-in
/// ChatGPT Codex Connector adapter; `custom` configures arbitrary HTML comment
/// markers and trigger text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewAdapter {
    /// Conary's vendor-neutral marker protocol (`conary-review-state:v1`,
    /// `conary-review-receipt:v1`, `/conary review`, and `[P0]`..`[P3]`);
    /// under a two-pass review its ask carries `conary-review-ask:v1`.
    #[default]
    Conary,
    /// Built-in adapter for the ChatGPT Codex Connector GitHub App.
    Codex,
    /// Custom marker-based GitHub reviewer protocol.
    Custom(CustomReviewAdapter),
}

impl ReviewAdapter {
    /// Parse a CLI/env specification: `"conary"`, `"codex"`, or a JSON value
    /// matching [`ReviewAdapter`] (e.g. `{"custom": {...}}`).
    pub fn parse(spec: &str) -> std::result::Result<Self, String> {
        let adapter = match spec.trim() {
            "conary" => Self::Conary,
            "codex" => Self::Codex,
            other if other.starts_with('{') || other.starts_with('"') => {
                serde_json::from_str::<Self>(other)
                    .map_err(|_| "invalid review adapter JSON".to_owned())?
            }
            _ => {
                return Err(
                    "unknown review adapter: expected `conary`, `codex`, or a JSON adapter object"
                        .into(),
                );
            }
        };
        adapter.validate().map_err(|e| e.to_string())?;
        Ok(adapter)
    }

    /// Check that custom adapter fields are well-formed. Error messages name
    /// only options, never configured values (`schema::Consistent`).
    pub fn validate(&self) -> super::persist::Result<()> {
        let Self::Custom(c) = self else {
            return Ok(());
        };
        let valid_token =
            |s: &str| !s.is_empty() && !s.chars().any(|ch| ch.is_whitespace() || ch.is_control());
        if !valid_token(&c.check_name) {
            return Err(
                "settings.review_adapter.custom.check_name must be a non-empty token".into(),
            );
        }
        if c.ask_comment
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
        {
            return Err("settings.review_adapter.custom.ask_comment must not be blank".into());
        }
        if !valid_token(&c.state_marker) || c.state_marker.contains("-->") {
            return Err(
                "settings.review_adapter.custom.state_marker must be a non-empty marker name"
                    .into(),
            );
        }
        if !valid_token(&c.receipt_marker) || c.receipt_marker.contains("-->") {
            return Err(
                "settings.review_adapter.custom.receipt_marker must be a non-empty marker name"
                    .into(),
            );
        }
        if c.state_marker == c.receipt_marker {
            return Err(
                "settings.review_adapter.custom.receipt_marker must differ from settings.review_adapter.custom.state_marker"
                    .into(),
            );
        }
        Ok(())
    }

    fn with_adapter<'a, R>(&'a self, f: impl FnOnce(&dyn ReviewerAdapter<'a>) -> R) -> R {
        match self {
            Self::Conary => {
                let adapter = marker::MarkerAdapter::conary();
                f(&adapter)
            }
            Self::Codex => f(&codex::CodexAdapter),
            Self::Custom(c) => {
                let adapter = marker::MarkerAdapter {
                    check_name: &c.check_name,
                    ask_comment: c.ask_comment.as_deref(),
                    state_marker: &c.state_marker,
                    receipt_marker: &c.receipt_marker,
                    ask_marker: None,
                };
                f(&adapter)
            }
        }
    }

    /// The check name recorded in the ledger for this adapter's verdicts.
    pub fn check_name(&self) -> &str {
        self.with_adapter(|a| a.check_name())
    }

    /// The PR comment body posted to request a review when no `review_ask`
    /// door covers the repository.
    pub fn ask_comment(&self) -> Option<&str> {
        self.with_adapter(|a| a.ask_comment())
    }

    /// The PR comment posted to ask for a review, as [`Self::ask_comment`]
    /// says it, carrying a two-pass review's round context under this
    /// protocol's ask marker when it has one.
    pub fn ask(&self, context: Option<&super::passes::Context>) -> Option<String> {
        self.with_adapter(|a| {
            let comment = a.ask_comment()?;
            Some(match (context, a.ask_marker()) {
                (Some(context), Some(marker)) => {
                    format!("{comment}\n\n<!-- {marker} {} -->", context.mark())
                }
                _ => comment.to_owned(),
            })
        })
    }

    /// Parse the severity of a review thread's opening comment under this
    /// adapter's convention. Threads without a recognized mark default to `P1`.
    pub fn severity(&self, body: &str) -> Severity {
        self.with_adapter(|a| a.severity(body))
    }

    /// Everything the accounts `authors` admits said of `head` under this
    /// adapter's protocol.
    pub(crate) fn words<'a>(
        &self,
        head: &str,
        records: &'a [GithubReview],
        comments: &'a [Comment],
        authors: &crate::account::Accounts,
    ) -> Result<Said<'a>, ApiError> {
        self.with_adapter(|a| a.words(head, records, comments, authors))
    }
}

/// One thing the reviewer said of a head: its verdict, when GitHub dates
/// the post that says it (Unix seconds, 0 undated), the post's body, and
/// its address when GitHub gave one.
pub(crate) struct Word<'a> {
    pub verdict: Verdict,
    pub at: u64,
    pub body: &'a str,
    pub url: Option<&'a str>,
}

/// One thing the reviewer said of another head: that head's commit sha and
/// the word it posted there.
pub(crate) struct EarlierWord<'a> {
    pub head: String,
    pub word: Word<'a>,
}

/// Everything the reviewer said, as [`ReviewAdapter::words`] reads it.
pub(crate) struct Said<'a> {
    /// What it said of the head, its summary comments first and then its
    /// reviews, each as GitHub lists them.
    pub words: Vec<Word<'a>>,
    /// What it said of other heads, in the same order: evaluated only to carry
    /// a clean review when the head now has no word of its own.
    pub other: Vec<EarlierWord<'a>>,
    /// The rounds it took: its reviews with findings, at any head.
    pub rounds: u32,
    /// Those rounds GitHub gave an id and a commit, in GitHub's order.
    pub raised: Vec<super::Round>,
    /// Why one of its marks didn't parse, if one didn't: it says nothing, and
    /// the flow's decision waits on it ([`super::degraded`]).
    pub unparsed: Option<&'static str>,
}

/// What [`read`] needs to carry a clean review of an earlier head to the head
/// now via [`super::carry::kept`].
pub(super) struct Carry<'a> {
    /// Whether the PR has anything open that forbids carrying (unresolved
    /// review threads or requested changes).
    pub blocked: bool,
    /// Whether the carry rule holds between an earlier head and the head now,
    /// memoized across callers in the same read.
    pub kept: &'a mut dyn FnMut(&str, &mut super::Reads) -> bool,
}

/// What the reviewer last said of `head`, for each of the settings'
/// reviewers: the newest of its [`ReviewAdapter::words`], or a clean review
/// carried from an earlier head via [`super::carry::kept`] when `carry` is
/// supplied and every guard holds. Fails on a time GitHub gave that isn't one.
pub(super) fn read(
    head: &str,
    records: &[GithubReview],
    comments: &[Comment],
    since: Since,
    settings: &Settings,
    carry: Option<Carry<'_>>,
    reads: &mut super::Reads,
) -> Result<BTreeMap<String, Reviewer>, ApiError> {
    let Said {
        words,
        other,
        rounds,
        raised,
        unparsed,
    } = settings
        .review_adapter
        .words(head, records, comments, &settings.review_authors)?;
    reads.mark(super::Mark::Review, unparsed);
    let mut said = Reviewer {
        changed: since.changed(),
        rounds,
        raised,
        ..Reviewer::default()
    };
    for w in words {
        if w.at >= said.at {
            said.verdict = Some(w.verdict);
            said.at = w.at;
            said.source = Some(w.body.to_owned());
        }
    }
    let mut reviewers: BTreeMap<String, Reviewer> = settings
        .reviewers
        .iter()
        .map(|name| (name.clone(), said.clone()))
        .collect();
    if let Some(carry) = carry {
        carry_clean(
            &mut reviewers,
            &other,
            since,
            unparsed.is_some(),
            carry,
            reads,
        );
    }
    Ok(reviewers)
}

/// The one earlier clean review that may carry to the head now, before the
/// carry rule ([`super::carry::kept`]) checks its commit and diff: among all
/// words on earlier heads, every word at the newest timestamp must be a clean
/// review of the same head, and undated words mixed with dated ones carry
/// nothing. Any newer finding or running review, or any same-second tie with
/// a non-clean word or another head, carries nothing.
fn newest_clean<'a>(other: &'a [EarlierWord<'a>]) -> Option<&'a EarlierWord<'a>> {
    let newest = other.iter().map(|e| e.word.at).max()?;
    if newest > 0 && other.iter().any(|e| e.word.at == 0) {
        return None;
    }
    let mut chosen: Option<&EarlierWord<'a>> = None;
    for entry in other.iter().filter(|e| e.word.at == newest) {
        if entry.word.verdict != Verdict::Clean {
            return None;
        }
        if let Some(prev) = chosen
            && prev.head != entry.head
        {
            return None;
        }
        chosen = Some(entry);
    }
    chosen
}

/// Carry an earlier head's clean review into each reviewer that has no word of
/// its own on the head now, failing closed on any blocking PR state, base
/// retarget, description edit, unparsed review mark, or failed carry check.
fn carry_clean(
    reviewers: &mut BTreeMap<String, Reviewer>,
    other: &[EarlierWord<'_>],
    since: Since,
    unparsed: bool,
    carry: Carry<'_>,
    reads: &mut super::Reads,
) {
    // A reviewer's post binds only its commit, never the base or description,
    // and `since.pushed` dates only the current head, not an earlier one. So
    // any retarget or edit on record, any unparsed review mark, or any
    // unresolved thread or requested change blocks carrying.
    if carry.blocked || unparsed || since.retargeted.is_some() || since.edited.is_some() {
        return;
    }
    let Some(candidate) = newest_clean(other) else {
        return;
    };
    for reviewer in reviewers.values_mut() {
        if reviewer.verdict.is_none() && (carry.kept)(&candidate.head, reads) {
            reviewer.verdict = Some(Verdict::Clean);
            reviewer.at = candidate.word.at;
            reviewer.source = Some(candidate.word.body.to_owned());
        }
    }
}

/// The latest native review state per account, shared by reading and the
/// final admission check so a same-head request for changes cannot race in.
pub(super) fn changes_requested(records: &[GithubReview]) -> bool {
    let mut verdicts = BTreeMap::new();
    for r in records {
        if let (Some(who), Some(state)) = (&r.user, &r.state)
            && matches!(
                state.as_str(),
                "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
            )
        {
            verdicts.insert(who.id, state);
        }
    }
    verdicts.values().any(|s| s.as_str() == "CHANGES_REQUESTED")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pr_changed_at_or_after_its_push_is_changed() {
        let since = |edited, retargeted, pushed| Since {
            edited,
            retargeted,
            pushed,
        };
        for changed in [
            since(Some(2), None, Some(1)),
            since(None, Some(2), Some(1)),
            since(None, Some(1), Some(1)),
            since(Some(1), None, None),
        ] {
            assert!(changed.changed(), "{changed:?}");
        }
        for unchanged in [
            since(Some(1), Some(1), Some(2)),
            since(None, None, None),
            since(None, None, Some(2)),
        ] {
            assert!(!unchanged.changed(), "{unchanged:?}");
        }
    }

    fn earlier(head: &str, verdict: Verdict, at: u64, body: &'static str) -> EarlierWord<'static> {
        EarlierWord {
            head: head.into(),
            word: Word {
                verdict,
                at,
                body,
                url: None,
            },
        }
    }

    #[test]
    fn newest_clean_rejects_findings_running_ties_and_mixed_undated_words() {
        assert_eq!(newest_clean(&[]).map(|e| e.head.as_str()), None);
        assert_eq!(
            newest_clean(&[earlier("h1", Verdict::Clean, 100, "c1")]).map(|e| e.head.as_str()),
            Some("h1")
        );
        // Newer clean supersedes earlier findings on the same head.
        assert_eq!(
            newest_clean(&[
                earlier("h1", Verdict::Findings, 100, "f1"),
                earlier("h1", Verdict::Clean, 200, "c1"),
            ])
            .map(|e| e.head.as_str()),
            Some("h1")
        );
        // Newer findings or running refuse to carry.
        for bad in [Verdict::Findings, Verdict::Running] {
            assert!(
                newest_clean(&[
                    earlier("h1", Verdict::Clean, 100, "c1"),
                    earlier("h1", bad, 200, "b1"),
                ])
                .is_none(),
                "{bad:?}"
            );
            // Same-second tie with non-clean fails closed.
            assert!(
                newest_clean(&[
                    earlier("h1", Verdict::Clean, 100, "c1"),
                    earlier("h1", bad, 100, "b1"),
                ])
                .is_none(),
                "tie {bad:?}"
            );
        }
        // Same-second tie across two heads fails closed.
        assert!(
            newest_clean(&[
                earlier("h1", Verdict::Clean, 100, "c1"),
                earlier("h2", Verdict::Clean, 100, "c2"),
            ])
            .is_none()
        );
        // Undated word mixed with dated words fails closed.
        assert!(
            newest_clean(&[
                earlier("h1", Verdict::Findings, 0, "f0"),
                earlier("h1", Verdict::Clean, 100, "c1"),
            ])
            .is_none()
        );
    }

    #[test]
    fn carry_clean_handles_each_reviewer_independently_and_fails_closed() {
        let other = [earlier("h1", Verdict::Clean, 100, "clean body")];
        let mut reviewers = BTreeMap::from([
            (
                "primary".into(),
                Reviewer {
                    verdict: Some(Verdict::Running),
                    at: 200,
                    source: Some("running body".into()),
                    ..Reviewer::default()
                },
            ),
            ("secondary".into(), Reviewer::default()),
        ]);
        let mut calls = 0usize;
        carry_clean(
            &mut reviewers,
            &other,
            Since::default(),
            false,
            Carry {
                blocked: false,
                kept: &mut |sha, _| {
                    calls += 1;
                    sha == "h1"
                },
            },
            &mut Default::default(),
        );
        // Primary keeps its own verdict; secondary carries the earlier clean word.
        assert_eq!(reviewers["primary"].verdict, Some(Verdict::Running));
        assert_eq!(reviewers["primary"].at, 200);
        assert_eq!(reviewers["secondary"].verdict, Some(Verdict::Clean));
        assert_eq!(reviewers["secondary"].at, 100);
        assert_eq!(reviewers["secondary"].source.as_deref(), Some("clean body"));
        assert_eq!(calls, 1);

        // Blocked, unparsed, retargeted, or edited never calls kept and carries nothing.
        for (blocked, unparsed, since) in [
            (true, false, Since::default()),
            (false, true, Since::default()),
            (
                false,
                false,
                Since {
                    retargeted: Some(50),
                    pushed: Some(300),
                    ..Since::default()
                },
            ),
            (
                false,
                false,
                Since {
                    edited: Some(50),
                    pushed: Some(300),
                    ..Since::default()
                },
            ),
        ] {
            let mut r = BTreeMap::from([("reviewer".into(), Reviewer::default())]);
            let mut called = 0usize;
            carry_clean(
                &mut r,
                &other,
                since,
                unparsed,
                Carry {
                    blocked,
                    kept: &mut |_, _| {
                        called += 1;
                        true
                    },
                },
                &mut Default::default(),
            );
            assert_eq!(r["reviewer"].verdict, None);
            assert_eq!(called, 0);
        }
    }
}
