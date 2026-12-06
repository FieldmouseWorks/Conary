//! The two-pass review shape (burrow#1695), `settings.review_shape` set to
//! `two_pass`: one full review of the change, a fix round, one review of
//! that fix, and at most one more fix round. No third review starts, and
//! the round limit never waits on the owner.
//!
//! - A finding a review author opened below `settings.review_blocks` starts
//!   no fix round: it's listed once in the PR's follow-up issue, answered
//!   and resolved ([`super::followup`]). Anyone else's thread, or one whose
//!   opening comment can't be read, blocks.
//! - The second review is asked with its round and `since`, the commit the
//!   first review read, so it reads the fix's own diff (`since..head`) as
//!   well as whether each earlier finding held ([`Context`]).
//! - Once the second review's fix round has ended, no fix round follows: a
//!   P0 or P1 the second review (or a later one) raised goes to the judge,
//!   even when that fix fixed it, since no review checks the fix; anything
//!   lower that the fix didn't fix, or that's still open, is listed in the
//!   follow-up issue, and the PR goes on.
//!
//! Which round raised a thread is GitHub's to say: the review its first
//! comment was posted in ([`ReviewThread::review`]), among the reviewer's
//! reviews with findings ([`Reviewer::raised`]). Only what GitHub can't
//! keep is the flow's own: the rounds a fix was handed for
//! ([`Memory::fix_rounds`]), the threads a fix answered unfixed
//! ([`Memory::unfixed`]) and the heads fix rounds left
//! ([`Memory::fix_heads`]). Past the cap, a head no review read goes to the
//! judge unless the last fix round left it ([`unread`]).
use super::*;
use conary_core::plugin::Severity;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// The most reviews with findings, and fix rounds, a two-pass review takes.
pub const CAP: u32 = 2;

/// What every flow-account reply that lists a thread in the follow-up issue
/// carries: how a later pass reads that it was listed.
pub(super) const LISTED: &str = "<!-- conary-followup:listed -->";

/// The shape of a PR's review loop (`settings.review_shape`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ReviewShape {
    /// Reviews and fix rounds until the reviewers are clean or
    /// `settings.rounds` rounds had findings; then a judge.
    #[default]
    Rounds,
    /// One full review, one review of its fix, two fix rounds at most.
    TwoPass,
}

/// The round a two-pass review's ask is for, as the reviewer reads it from
/// the ask: `round` 1 is the full review; 2 checks the fix, reading
/// `since..head` and whether each earlier finding held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Context {
    pub round: u32,
    /// The commit the first review read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

impl Context {
    /// Its JSON, as the ask comment's marker carries it.
    pub fn mark(&self) -> String {
        serde_json::to_string(self).expect("serializable context")
    }
    /// Its environment, as the review ask door is run with it.
    pub fn env(&self) -> Vec<(&'static str, String)> {
        let mut env = vec![("CONARY_REVIEW_ROUND", self.round.to_string())];
        if let Some(since) = &self.since {
            env.push(("CONARY_REVIEW_SINCE", since.clone()));
        }
        env
    }
}

/// The review rounds already present when the two-pass shape took effect:
/// excluded from the two-pass cap so existing PRs still get two passes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    #[serde(default)]
    pub rounds: u32,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub raised: BTreeSet<u64>,
}

/// Whether the PR's review takes the two-pass shape.
pub(super) fn on(f: &Facts) -> bool {
    f.settings.review_shape == ReviewShape::TwoPass
}

/// Anchor [`Memory::two_pass_baseline`] once when two-pass review takes effect,
/// and clear it when switched back so any later re-enabling starts fresh.
pub(super) fn anchor(f: &Facts, m: &mut Memory, preexisting: bool) {
    if !on(f) {
        m.two_pass_baseline = None;
        return;
    }
    if m.two_pass_baseline.is_some() || f.reviewers.is_empty() {
        return;
    }
    let baseline = if preexisting {
        Baseline {
            rounds: f.reviewers.values().map(|r| r.rounds).max().unwrap_or(0),
            raised: f
                .reviewers
                .values()
                .flat_map(|r| r.raised.iter().map(|x| x.review))
                .collect(),
        }
    } else {
        let rounds = f
            .reviewers
            .values()
            .map(|r| {
                let prior = r
                    .raised
                    .iter()
                    .filter(|x| x.head != f.revision.head)
                    .count() as u32;
                if r.raised.len() == r.rounds as usize {
                    prior
                } else if r.verdict == Some(Verdict::Findings) {
                    r.rounds.saturating_sub(1)
                } else {
                    r.rounds
                }
            })
            .max()
            .unwrap_or(0);
        let raised = f
            .reviewers
            .values()
            .flat_map(|r| {
                r.raised
                    .iter()
                    .filter(|x| x.head != f.revision.head)
                    .map(|x| x.review)
            })
            .collect();
        Baseline { rounds, raised }
    };
    m.two_pass_baseline = Some(baseline);
}

/// The reviewer rounds counted since the two-pass shape took effect.
pub(super) fn rounds(f: &Facts, m: &Memory) -> u32 {
    let raw = f.reviewers.values().map(|r| r.rounds).max().unwrap_or(0);
    let base = m.two_pass_baseline.as_ref().map_or(0, |b| b.rounds);
    raw.saturating_sub(base)
}

/// The reviewer's rounds GitHub gave an id and a commit since the two-pass
/// shape took effect: every reviewer of the settings reads the same review
/// authors, so the longest list excluding baselined rounds.
fn raised<'a>(f: &'a Facts, m: &Memory) -> Vec<&'a Round> {
    let all = f
        .reviewers
        .values()
        .map(|r| r.raised.as_slice())
        .max_by_key(|r| r.len())
        .unwrap_or_default();
    let Some(base) = &m.two_pass_baseline else {
        return all.iter().collect();
    };
    all.iter()
        .filter(|r| !base.raised.contains(&r.review))
        .collect()
}

/// Which round raised thread `t`, counted from one: none for a thread no
/// round of the reviewer's raised.
fn round(f: &Facts, m: &Memory, t: &ReviewThread) -> Option<usize> {
    let id = t.review?;
    raised(f, m)
        .iter()
        .position(|r| r.review == id)
        .map(|i| i + 1)
}

/// The severity thread `t` opens with, under the configured adapter: `P1`
/// when it has no comment to read.
pub(super) fn severity(f: &Facts, t: &ReviewThread) -> Severity {
    t.comments.first().map_or(Severity::P1, |c| {
        f.settings.review_adapter.severity(&c.body)
    })
}

fn by_reviewer(f: &Facts, t: &ReviewThread) -> bool {
    f.settings
        .review_authors
        .has(t.comments.first().and_then(|c| c.author.as_ref()))
}

/// Whether `t` is a finding at the top severity, P0 or P1.
fn top(f: &Facts, t: &ReviewThread) -> bool {
    severity(f, t) <= Severity::P1
}

/// Whether thread `t` starts a fix round: anything but a review author's
/// finding below `settings.review_blocks`.
fn blocks(f: &Facts, t: &ReviewThread) -> bool {
    !(by_reviewer(f, t) && severity(f, t) > f.settings.review_blocks)
}

/// Whether one of the flow's accounts listed `t` in the follow-up issue.
fn listed(f: &Facts, t: &ReviewThread) -> bool {
    t.comments
        .iter()
        .skip(1)
        .any(|c| f.settings.flow_authors.has(c.author.as_ref()) && c.body.contains(LISTED))
}

/// The open threads that block nothing: none unless the review is two-pass.
pub(super) fn low(f: &Facts) -> BTreeSet<String> {
    if !on(f) {
        return BTreeSet::new();
    }
    f.threads
        .iter()
        .filter(|(_, t)| !t.resolved && !blocks(f, t))
        .map(|(id, _)| id.clone())
        .collect()
}

/// Whether reviewer `r`'s findings on the head block nothing: each of its
/// rounds on this head raised threads, and only ones below
/// `settings.review_blocks`. Its word is then as good as clean.
pub(super) fn quiet(f: &Facts, r: &Reviewer) -> bool {
    if !on(f) || r.verdict != Some(Verdict::Findings) {
        return false;
    }
    let here: BTreeSet<u64> = r
        .raised
        .iter()
        .filter(|x| x.head == f.revision.head)
        .map(|x| x.review)
        .collect();
    let mut threads = f
        .threads
        .values()
        .filter(|t| t.review.is_some_and(|id| here.contains(&id)))
        .peekable();
    threads.peek().is_some() && threads.all(|t| !blocks(f, t))
}

/// Whether a fix round was handed for a round past the first: the last fix
/// round. Once it has ended no other follows.
pub(super) fn exhausted(f: &Facts, m: &Memory) -> bool {
    on(f)
        && raised(f, m)
            .into_iter()
            .skip(1)
            .any(|r| m.fix_rounds.contains(&r.review))
        && !f.jobs.get(&Kind::Findings).is_some_and(|j| j.state.live())
}

/// Whether a fix round that started on `head` speaks for a review: a
/// review with findings read it, or a fix round that did left it.
pub(super) fn cleared(f: &Facts, m: &Memory, head: &str) -> bool {
    raised(f, m).into_iter().any(|r| r.head == head) || m.fix_heads.contains(head)
}

/// Whether the head, past the cap, is one no review read and no fix round
/// left from one ([`cleared`]): a push nothing reviews any more, which a
/// judge reads rather than let it land on the reviews of other commits.
pub(super) fn unread(f: &Facts, m: &Memory, rounds: u32) -> bool {
    let read = !f.reviewers.is_empty()
        && f.reviewers
            .values()
            .all(|r| matches!(r.verdict, Some(Verdict::Clean | Verdict::Findings)));
    on(f) && rounds >= CAP && !read && !m.fix_heads.contains(&f.revision.head)
}

/// The round a fix handed now is for: the reviewer's latest with findings.
pub(super) fn fixing(f: &Facts, m: &Memory) -> Option<u64> {
    on(f)
        .then(|| raised(f, m).last().map(|r| r.review))
        .flatten()
}

/// Whether a round past the first raised a P0 or P1: the judge reads it,
/// fixed or not, since no review checks the fix that followed it.
pub(super) fn judged(f: &Facts, m: &Memory) -> bool {
    on(f)
        && f.threads
            .values()
            .any(|t| round(f, m, t).is_some_and(|n| n > 1) && top(f, t))
}

/// Why one thread is listed rather than fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Why {
    /// Below the blocking severity: it starts no fix round.
    Below,
    /// Left after the last fix round: unfixed, or still open.
    Left,
}

/// Each thread the flow lists in the follow-up issue now, by its id, with
/// whether it's still open and why: every open thread below the blocking
/// severity, and once the last fix round has ended, each of a review
/// author's P2s and P3s still open, or raised past the first round and
/// answered unfixed. A thread already listed isn't listed again.
pub(super) fn listing<'a>(f: &'a Facts, m: &Memory) -> Vec<(&'a str, &'a ReviewThread, Why)> {
    if !on(f) {
        return Vec::new();
    }
    let done = exhausted(f, m);
    f.threads
        .iter()
        .filter(|(_, t)| !listed(f, t))
        .filter_map(|(id, t)| {
            if !t.resolved && !blocks(f, t) {
                return Some((id.as_str(), t, Why::Below));
            }
            let left = !t.resolved
                || round(f, m, t).is_some_and(|n| n > 1) && m.unfixed.contains(id.as_str());
            (done && left && by_reviewer(f, t) && !top(f, t)).then_some((id.as_str(), t, Why::Left))
        })
        .collect()
}

/// The round context the reviewer is asked with, for a two-pass review:
/// the round its next review is, and for the second the commit the first
/// read.
pub(super) fn context(f: &Facts, m: &Memory) -> Option<Context> {
    if !on(f) {
        return None;
    }
    let round = rounds(f, m).saturating_add(1).min(CAP);
    Some(Context {
        round,
        since: (round > 1)
            .then(|| raised(f, m).first().map(|r| r.head.clone()))
            .flatten(),
    })
}

impl Settings {
    /// `review_blocks` is read only under the two-pass shape: set to anything
    /// but its default under another, it would say what nothing does.
    /// Errors name only options (`schema::Consistent`).
    pub(crate) fn validate_review_shape(&self) -> super::persist::Result<()> {
        if self.review_shape != ReviewShape::TwoPass
            && self.review_blocks != Settings::default().review_blocks
        {
            return Err(
                "settings.review_blocks is read only when settings.review_shape is two_pass".into(),
            );
        }
        Ok(())
    }
}
