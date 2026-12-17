//! What the reviewer said of a PR's head, read through the configured
//! [`ReviewAdapter`] from what `review_authors` post on the PR.
//!
//! Only posts by the configured review authors count, since anyone can write
//! HTML comment marks.

mod codex;
mod marker;

use serde::{Deserialize, Serialize};

use crate::api::{ApiError, Comment, Review as GithubReview};

/// What a reviewer said of a PR's head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Clean,
    Findings,
    Running,
}

/// GitHub's date `text` in Unix seconds, as the REST client reads its
/// answers' dates.
pub fn timestamp(text: &str) -> Result<u64, ApiError> {
    let t = text
        .parse::<jiff::Timestamp>()
        .map_err(|_| ApiError::new("GitHub returned an invalid timestamp"))?
        .as_second();
    u64::try_from(t).map_err(|_| ApiError::new("GitHub returned a pre-epoch timestamp"))
}

/// Protocol contract for a GitHub-posting reviewer adapter: how to read its
/// verdicts from PR reviews and comments, and the check name its word is
/// recorded under in the ledger.
pub(crate) trait ReviewerAdapter<'a> {
    fn check_name(&self) -> &'a str;
    fn words<'b>(
        &self,
        head: &str,
        records: &'b [GithubReview],
        comments: &'b [Comment],
        authors: &crate::account::Accounts,
    ) -> Result<Said<'b>, ApiError>;
}

/// Configuration for a custom marker-based GitHub reviewer adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CustomReviewAdapter {
    /// Check name recorded in the ledger for this reviewer's verdicts.
    #[schemars(extend("x-spender" = false))]
    pub check_name: String,
    /// Optional PR comment body associated with trigger comments; `null` disables it.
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

/// Which GitHub-posting reviewer protocol ledger ingest speaks.
/// The default (`conary`) is vendor-neutral; `codex` selects the built-in
/// ChatGPT Codex Connector adapter; `custom` configures arbitrary HTML comment
/// markers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewAdapter {
    /// Conary's vendor-neutral marker protocol (`conary-review-state:v1`,
    /// `conary-review-receipt:v1`).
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
    pub fn parse(spec: &str) -> Result<Self, String> {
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
        adapter.validate()?;
        Ok(adapter)
    }

    /// Check that custom adapter fields are well-formed.
    pub fn validate(&self) -> Result<(), String> {
        let Self::Custom(c) = self else {
            return Ok(());
        };
        let valid_token =
            |s: &str| !s.is_empty() && !s.chars().any(|ch| ch.is_whitespace() || ch.is_control());
        if !valid_token(&c.check_name) {
            return Err("review_adapter.custom.check_name must be a non-empty token".into());
        }
        if c.ask_comment
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
        {
            return Err("review_adapter.custom.ask_comment must not be blank".into());
        }
        if !valid_token(&c.state_marker) || c.state_marker.contains("-->") {
            return Err(
                "review_adapter.custom.state_marker must be a non-empty marker name".into(),
            );
        }
        if !valid_token(&c.receipt_marker) || c.receipt_marker.contains("-->") {
            return Err(
                "review_adapter.custom.receipt_marker must be a non-empty marker name".into(),
            );
        }
        if c.state_marker == c.receipt_marker {
            return Err(
                "review_adapter.custom.receipt_marker must differ from review_adapter.custom.state_marker"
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
                    state_marker: &c.state_marker,
                    receipt_marker: &c.receipt_marker,
                };
                f(&adapter)
            }
        }
    }

    /// The check name recorded in the ledger for this adapter's verdicts.
    pub fn check_name(&self) -> &str {
        self.with_adapter(|a| a.check_name())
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
/// the post that says it (Unix seconds, 0 undated), and its address when
/// GitHub gave one.
pub(crate) struct Word<'a> {
    pub verdict: Verdict,
    pub at: u64,
    pub url: Option<&'a str>,
}

/// Everything the reviewer said about `head`, as [`ReviewAdapter::words`] reads it.
pub(crate) struct Said<'a> {
    pub words: Vec<Word<'a>>,
}
