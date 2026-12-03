//! The reviewer's part of a PR's step, as burrow's steward takes it
//! (review_step.py, and the review part of step.py): what the reviewer said
//! of the head ([`super::reviews`]) and what that leaves the PR waiting on.
//! The reviewer reviews each push a person makes on its own; the flow asks
//! it to look when a look is owed that no push will bring, and at once for
//! each head an App put there, which it reviews only when asked.
use super::decide::{self, Decision};
use super::*;

/// A person's push the reviewer hasn't begun on after this long is asked
/// for. It only covers the connector's start: a review that's coming shows
/// within a minute or two of the push, so past this one has been dropped.
pub(crate) const QUIET: u64 = 5 * 60;
/// A head the reviewer has said nothing of this long after it was first
/// asked for (or, never asked, after the flow first saw it) is the owner's
/// to hear of.
pub(super) const LOST: u64 = 120 * 60;
/// One head is asked for at most this often.
const AGAIN: u64 = 3600;

/// What's said when the flow asks for a look at a head no push brings one to.
pub(super) const ANSWERED: &str = "Every finding is answered; this head has no push to review.";

pub(super) enum Look {
    Next(Decision),
    /// The reviewers are done with this head. `capped`: past the round
    /// limit without being clean. `changed`: clean, but the PR was
    /// retargeted or edited after its push, which their word can't cover.
    Settled {
        capped: bool,
        changed: bool,
    },
}

fn wait(stage: Stage, until: Option<u64>, why: &str) -> Look {
    Look::Next(decide::wait(stage, until, why))
}

/// Ask the reviewer to look at the head, unless it was asked for this head
/// within the hour; then wait for that hour to pass.
fn ask(f: &Facts, m: &Memory, now: u64, why: &str, description: &str) -> Look {
    match &m.asked {
        Some((head, at)) if head == &f.revision.head && now < at.saturating_add(AGAIN) => {
            wait(Stage::Review, Some(at.saturating_add(AGAIN)), description)
        }
        _ => Look::Next(decide::at(
            Stage::Review,
            Step::AskReview(why.into()),
            description,
        )),
    }
}

pub(super) fn look(f: &Facts, m: &mut Memory, now: u64, request_review: bool) -> Look {
    // A two-pass review ([`super::passes`]) has a fixed end: no review past
    // its second, whatever `settings.rounds` says, and findings below the
    // blocking severity are as good as clean once they're listed.
    let passes = super::passes::on(f);
    let rounds = if passes {
        super::passes::rounds(f, m)
    } else {
        f.reviewers.values().map(|r| r.rounds).max().unwrap_or(0)
    };
    let limit = if passes {
        super::passes::CAP
    } else {
        f.settings.rounds
    };
    let mut clean = !f.reviewers.is_empty()
        && f.reviewers
            .values()
            .all(|r| r.verdict == Some(Verdict::Clean) || super::passes::quiet(f, r));
    // The stuck role's job, no longer running (or the branch would still be
    // its), that didn't answer: no loop is broken on nothing, and a head
    // that isn't clean waits until it moves ([`super::stuck::settle`]).
    let handed = super::stuck::looped(m);
    if !clean && handed.is_some_and(|h| !h.answered) {
        return wait(Stage::Fix, None, super::stuck::ENDED);
    }
    // Past the limit the flow stops waiting on the reviewers: a fix job, or
    // with a `job` plugin the stuck role, settles what's left on its
    // merits, and a judge decides whether it lands. The reviewer still
    // reviews each push; it just isn't waited for.
    let mut capped = !clean && rounds >= limit;
    // Documentation alone that isn't R2 needs green CI and no review round.
    let unreviewed = !clean && !(f.classified.review() && request_review);
    if unreviewed {
        (clean, capped) = (true, false);
    }
    // Once the loop went to the stuck role and its job ended, no fix round
    // follows: the head it left gets one more review, and the judge decides.
    let broken = handed.filter(|h| h.answered).map(|h| h.head.clone());
    let again = broken.as_ref().is_some_and(|h| *h != f.revision.head);
    // Findings the flow conceded to the judge on this head get no other
    // review round ([`super::stuck::concede`]). Neither this nor a broken
    // loop is undone by documentation's waiver or a clean word: what the
    // flow sent to the judge, the judge decides.
    let conceded = m.conceded.as_deref() == Some(f.revision.head.as_str());
    capped |= broken.is_some() || conceded;
    // An answered P2 or P3 raised again blocks nothing when the switch says
    // the judge reads it.
    let disputed = super::stuck::disputed(f);
    // Open threads below a two-pass review's blocking severity block
    // nothing: they're listed first, before any fix round is handed.
    let low = super::passes::low(f);
    let blocking_none = disputed.union(&low).count() as u32;
    let what = f.open_threads > blocking_none || f.changes_requested;
    if !super::passes::listing(f, m).is_empty() {
        return Look::Next(decide::at(
            Stage::Review,
            Step::FollowUp,
            "Listing the findings this review doesn't fix in the PR's follow-up issue",
        ));
    }
    let age = now.saturating_sub(m.seen);
    // A two-pass review at its cap waits on no reviewer and asks none, on
    // any path: no third review starts.
    let waiting: Vec<_> = if clean || capped && (passes || !again) {
        Vec::new()
    } else {
        f.reviewers
            .iter()
            .filter(|(_, r)| !matches!(r.verdict, Some(Verdict::Clean | Verdict::Findings)))
            .collect()
    };
    if !waiting.is_empty() || f.reviewers.is_empty() && !unreviewed {
        // One reviewer's threads needn't wait for another to finish.
        if what && broken.is_none() {
            return findings(f, m, now, (rounds, false), &disputed);
        }
        if f.reviewers.is_empty() {
            return wait(Stage::Review, None, "No reviewer can review it");
        }
        for (name, r) in &waiting {
            if r.verdict.is_none() {
                // With no account to read its word from, asking would
                // start a review nothing can count.
                if f.settings.review_authors.is_empty() {
                    return wait(
                        Stage::Review,
                        None,
                        "No review author is set to read its review from",
                    );
                }
                let description = format!("Waiting for {name}'s review of this commit");
                let head = head_short(f);
                if f.head_by_app {
                    let why = format!("{head} was pushed by an App, reviewed only when asked.");
                    return ask(f, m, now, &why, &description);
                }
                if age >= QUIET {
                    let why = format!("No review of {head} came after its push.");
                    return ask(f, m, now, &why, &description);
                }
                return wait(
                    Stage::Review,
                    Some(m.seen.saturating_add(QUIET)),
                    &description,
                );
            }
        }
        let (name, _) = waiting[0];
        return wait(
            Stage::Review,
            None,
            &format!("{name} is reviewing this commit"),
        );
    }
    if what && broken.is_some() {
        if f.open_threads == 0 {
            return wait(
                Stage::Review,
                None,
                "Changes requested on the stuck role's head: waiting for that review",
            );
        }
        return concede("The stuck role is done: conceding its open findings to the judge");
    }
    if what {
        // Once a two-pass review's last fix round has ended, none follows:
        // what's still open, the follow-up issue took if it could, and the
        // rest the judge reads.
        if super::passes::exhausted(f, m) {
            if super::stuck::conceding(f, m).is_empty() {
                return wait(
                    Stage::Review,
                    None,
                    "The last fix round ended with changes requested no thread holds",
                );
            }
            return concede(
                "This review's two passes are done: conceding its open findings to the judge",
            );
        }
        return findings(f, m, now, (rounds, capped), &disputed);
    }
    if !disputed.is_empty() {
        return concede("Conceding answered P2s raised again to the judge");
    }
    if !clean && !capped {
        // Every finding answered without a new commit: the reviewers that
        // had findings look again, once their answers have settled.
        let description = format!("Findings answered; review round {} next", rounds + 1);
        let mut until = None;
        for r in f.reviewers.values() {
            if r.verdict == Some(Verdict::Findings) {
                let due = r.at.saturating_add(f.settings.settle_delay);
                if now > due {
                    return ask(f, m, now, ANSWERED, &description);
                }
                until = Some(until.map_or(due + 1, |u: u64| u.min(due + 1)));
            }
        }
        return wait(Stage::Review, until, &description);
    }
    // A two-pass review's end goes to the judge only for a P0 or P1 a round
    // past the first raised, a head no review read that the last fix round
    // didn't leave, or a finding conceded to it; anything lower went to the
    // follow-up issue, and the PR goes on.
    if passes {
        capped = super::passes::judged(f, m)
            || super::passes::unread(f, m, rounds)
            || conceded
            || broken.is_some();
    }
    Look::Settled {
        capped,
        changed: clean && !unreviewed && f.reviewers.values().any(|r| r.changed),
    }
}

/// Another fix round is due on open findings after `rounds` rounds
/// (`capped`, past the limit): the stuck role's instead, when one of its
/// triggers holds ([`super::stuck::trigger`]). The first fix round fixes
/// the diff fix growth is measured against.
fn findings(
    f: &Facts,
    m: &mut Memory,
    now: u64,
    (rounds, capped): (u32, bool),
    disputed: &std::collections::BTreeSet<String>,
) -> Look {
    if let Some((why, detail)) = super::stuck::trigger(f, m, rounds, disputed) {
        return Look::Next(decide::stuck(f, m, now, why, detail));
    }
    let mut decision = decide::hand(f, m, now, Kind::Findings, true);
    if decision.1 == Step::HandFix(Kind::Findings)
        && let Some(diff) = f.diff
    {
        m.original.get_or_insert(diff);
    }
    if capped && super::passes::on(f) {
        decision.2 = format!(
            "The last fix round, after the review of the first: {}",
            decision.2
        );
    } else if capped {
        decision.2 = format!("Past the review-round limit ({rounds}): {}", decision.2);
    }
    Look::Next(decision)
}

fn concede(why: &str) -> Look {
    Look::Next(decide::at(Stage::Review, Step::Concede, why))
}

/// Whether an App put the head on the branch: the account that pushed it,
/// as GitHub's activity says, or, with no push of it on record (an App's PR
/// opened on it, or a push the activity hasn't caught up with yet), the
/// account that opened the PR. Who opened the PR says nothing of a head
/// someone else pushed since: a fix job's App push to a person's PR is
/// still reviewed only when asked.
pub(super) fn by_app(opener: &crate::api::User, pusher: Option<&crate::api::User>) -> bool {
    pusher.unwrap_or(opener).kind == "Bot"
}

fn head_short(f: &Facts) -> &str {
    let head = &f.revision.head;
    &head[..head.len().min(7)]
}

/// Whether the owner should hear that no review came: one of the reviewers
/// has said nothing of a head [`LOST`] after it was first asked for, or,
/// never asked, after the flow first saw it.
pub(super) fn overdue(f: &Facts, m: &Memory, now: u64) -> bool {
    let since = match &m.first_asked {
        Some((head, at)) if head == &f.revision.head => (*at).max(m.seen),
        _ => m.seen,
    };
    f.classified.review()
        && now.saturating_sub(since) >= LOST
        && f.reviewers.values().any(|r| r.verdict.is_none())
}
