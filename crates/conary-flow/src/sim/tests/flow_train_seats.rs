//! A PR in its train keeps its seat only for what says "try later"
//! (Conary#678): a read or write that can never answer for it as it stands
//! takes it out, saying why, so it doesn't stall the train behind it, and
//! one PR's failed write doesn't hold the others' landings for its backoff.
//! Forwards stays strict throughout: nothing lands on what wasn't read.
use super::flow_degraded::ops;
use super::flow_pass_case::{Case, REPO};
use super::flow_pass_train::{gate, in_flight, joined, seated_and_gating, train_repo};
use super::head;
use crate::flow::*;
use crate::sim::{Call, Hub, On};
use serde_json::json;

/// PR 3 seated in a gating candidate, and PR 5 seated behind it, `arm`
/// done before the pass that first publishes PR 3's wait in its train.
fn two_seated(c: &Case, arm: fn(&Hub)) -> conary_core::CandidateId {
    let (id, _) = seated_and_gating(c);
    // PR 5 is made from PR 3's snapshot, so before `arm` touches it.
    super::flow_pass_slots::another(c, 5);
    c.hub
        .post_status(&head(5), json!({"context": "machine", "state": "success"}));
    arm(&c.hub);
    // PR 5 joins; PR 3 may already be leaving on what `arm` did.
    c.pass(jobs::now() + 2, false);
    assert!(joined(c) >= 1);
    id
}

/// The next call `on` covers fails as GitHub's own error, and only it.
fn once(h: &Hub, on: On, call: Call) {
    h.fail(on.clone());
    h.race(on.clone(), move |h| h.race(on, move |h| h.heal(call)));
}

/// A read or write that can never answer for PR 3 as it stands takes it out
/// of the train, and the PR behind it lands in the next candidate. At
/// 735781e each kept PR 3 seated, its candidate in flight and the train
/// stalled, through every pass.
#[test]
fn what_never_answers_takes_a_pr_out_and_the_next_candidate_lands() {
    type Arm = fn(&Hub);
    let rows: &[(&str, Arm)] = &[
        ("a snapshot cut short for its size", |h| {
            let mut s = h.snapshot(REPO, 3).unwrap();
            s.complete = false;
            h.flow_snapshot(REPO, 3, s);
        }),
        ("a comparison GitHub refuses", |h| {
            h.refuse_with(On::from(Call::CompareCommits).with(&head(3)), "Not Found")
        }),
        ("a status write GitHub refuses", |h| {
            h.refuse_with(
                On::from(Call::FlowStatus).with(&head(3)),
                "Resource not accessible by integration",
            )
        }),
    ];
    let mut failed = Vec::new();
    for (what, arm) in rows {
        let c = train_repo();
        // Armed before PR 3's wait is published: a seat whose grant is given
        // again unchanged writes nothing (Conary#680), so a refusal that
        // only starts then refuses nothing until it must be published again.
        let first = two_seated(&c, *arm);
        let now = jobs::now();
        let mut said = None;
        for t in [3, 4, 5, 6] {
            let reports = c.pass(now + t, false);
            said = reports
                .iter()
                .find(|r| r.pr == 3)
                .and_then(|r| r.next.clone());
        }
        let said = said.map(|n| (n.step, n.description));
        if c.hub.merged(REPO, 3).is_some() {
            failed.push(format!("{what}: landed on what wasn't read: {said:?}"));
            continue;
        }
        if ops(&c, "leave").is_empty() {
            failed.push(format!("{what}: kept its seat: {said:?}"));
            continue;
        }
        // The PR behind it is in a candidate of its own, and lands.
        let Some((_, commit)) = in_flight(&c).filter(|(id, _)| *id != first) else {
            failed.push(format!("{what}: no next candidate: {said:?}"));
            continue;
        };
        gate(&c, &commit, "success");
        c.pass(now + 7, false);
        if c.hub.merged(REPO, 5).is_none() || c.hub.merged(REPO, 3).is_some() {
            failed.push(format!("{what}: the next candidate didn't land: {said:?}"));
        }
    }
    assert!(failed.is_empty(), "failed: {failed:#?}");
}

/// A write GitHub couldn't take just now, on the PR seated behind, doesn't
/// hold the train's landing of the PR ahead for its backoff: the pass after
/// lands it. At 735781e the PR behind was in its retry for a minute, and
/// the train wasn't stepped until it ended.
#[test]
fn one_seated_prs_failed_write_does_not_hold_the_others_landing() {
    let c = train_repo();
    let (_, commit) = seated_and_gating(&c);
    super::flow_pass_slots::another(&c, 5);
    c.hub
        .post_status(&head(5), json!({"context": "machine", "state": "success"}));
    let now = jobs::now();
    c.pass(now + 2, false);
    assert_eq!(joined(&c), 2);
    gate(&c, &commit, "success");
    once(
        &c.hub,
        On::from(Call::FlowStatus).with(&head(5)),
        Call::FlowStatus,
    );
    let reports = c.pass(now + 3, false);
    // Not on what wasn't written: the pass whose write failed doesn't step.
    assert!(c.hub.merged(REPO, 3).is_none(), "{reports:?}");
    let reports = c.pass(now + 4, false);
    assert!(c.hub.merged(REPO, 3).is_some(), "{reports:?}");
    assert_eq!(ops(&c, "leave"), Vec::<serde_json::Value>::new());
}

/// The record of a degraded read names the cause GitHub gave, by its kind,
/// in the ledger's op, the decision's `degraded` with since when the ledger
/// has held it, and the description shown. At 735781e a fault built
/// without a cause said only "GitHub couldn't be asked just now", and no
/// entry said since when.
#[test]
fn a_degraded_read_names_its_cause_and_since_when() {
    let c = Case::new();
    let now = jobs::now() + 10_000;
    c.pass(now - 1, false);
    c.clean_review();
    c.hub.fail(Call::Files);
    let reports = c.pass(now, false);
    let three = reports.iter().find(|r| r.pr == 3).unwrap();
    let next = serde_json::to_value(three.next.as_ref().unwrap()).unwrap();
    let why = "GitHub unavailable: HTTP 500";
    let op = &ops(&c, "degraded")[0];
    let body = op.pointer("/op/body").or(op.pointer("/body")).unwrap();
    assert_eq!(body["why"], why, "{body}");
    assert_eq!(next["degraded"][0]["why"], why, "{next}");
    assert!(next["degraded"][0]["since"].is_u64(), "{next}");
    assert!(
        next["description"]
            .as_str()
            .is_some_and(|d| d.contains(why)),
        "{next}"
    );
}

/// Whether a degraded read keeps a seat follows its cause alone: every
/// cause GitHub unavailable can give is told apart from a refusal and from
/// a read cut short by its size, by what its `why` says.
#[test]
fn a_read_keeps_a_seat_only_for_a_cause_that_passes() {
    use crate::api::{ApiCause, ApiError};
    use std::io::ErrorKind;
    let unavailable = [
        ApiCause::HttpStatus(502),
        ApiCause::PrimaryRateLimit(403),
        ApiCause::SecondaryRateLimit(429),
        ApiCause::Http403UnreadableBody,
        ApiCause::GraphQlRateLimit,
        ApiCause::Timeout,
        ApiCause::BodyStalled,
        ApiCause::ConnectionFailed,
        ApiCause::HostNotFound,
        ApiCause::Io(ErrorKind::ConnectionReset),
        ApiCause::Proxy(Some(503)),
        ApiCause::TokenUnavailable,
        ApiCause::Lagging,
        ApiCause::PagedTimeout {
            within_secs: 300,
            pages: 40,
        },
    ];
    let refused = [
        ApiCause::HttpStatus(403),
        ApiCause::HttpStatus(404),
        ApiCause::GraphQlErrors,
        ApiCause::TokenFailed,
        ApiCause::Transport,
    ];
    let errors = unavailable
        .into_iter()
        .map(|c| ApiError::unavailable(c, "x"))
        .chain(
            refused
                .into_iter()
                .map(|c| ApiError::new("x").with_cause(c)),
        );
    for error in errors {
        let read = Degradation::new(
            Degraded::Read {
                read: Reading::Commits,
            },
            degraded::why(&error),
        );
        let paged = matches!(error.cause(), Some(ApiCause::PagedTimeout { .. }));
        assert_eq!(error.passes(), error.unavailable && !paged, "{error:?}");
        assert_eq!(degraded::later(&read), error.passes(), "{read:?}");
    }
}

/// A degraded read's wait says its cause within the 140 characters of a
/// GitHub status, for the longest read and the longest causes there are.
#[test]
fn the_longest_degraded_read_still_says_its_cause() {
    use crate::api::{ApiCause, ApiError};
    for cause in [
        ApiCause::SecondaryRateLimit(403),
        ApiCause::Http403UnreadableBody,
        ApiCause::Io(std::io::ErrorKind::StaleNetworkFileHandle),
    ] {
        let said = cause.to_string();
        let longest = Degradation::new(
            Degraded::Read {
                read: Reading::Observations,
            },
            degraded::why(&ApiError::unavailable(cause, "x")),
        );
        let next = degraded::waiting(
            &[longest],
            |_| false,
            Level::Medium,
            None,
            &REPO.parse().unwrap(),
            3,
        );
        assert!(
            next.description
                .ends_with(&format!("(GitHub unavailable: {said})")),
            "{}",
            next.description
        );
    }
}

/// A seated PR whose evidence lookup GitHub refuses, with its candidate's
/// gate passed, never lands on evidence that wasn't verified: its wait at
/// the proof stage is no grant, so its settled status is withdrawn before
/// the train steps, and the train takes it out as unsettled rather than
/// stall behind a refusal that may never end.
#[test]
fn a_refused_evidence_lookup_lands_nothing_and_holds_no_train() {
    let c = train_repo();
    let (_, commit) = seated_and_gating(&c);
    gate(&c, &commit, "success");
    // The decision's lookup is refused; the train's own reads aren't.
    c.hub.refuse_with(Call::Artifacts, "Not Found");
    c.hub.race(Call::Artifacts, |h| {
        h.race(Call::Artifacts, |h| h.heal(Call::Artifacts))
    });
    let now = jobs::now();
    let reports = c.pass(now + 2, false);
    let three = reports.iter().find(|r| r.pr == 3).unwrap();
    let next = three.next.as_ref().unwrap();
    assert_eq!(next.stage, Stage::Proof, "{three:?}");
    assert!(c.hub.merged(REPO, 3).is_none(), "{three:?}");
    assert_eq!(ops(&c, "leave").len(), 1, "{three:?}");
}

/// A seated PR whose producer evidence can't be read for want of the
/// machine's producer keys keeps its seat, as an answer that doesn't read
/// does (Conary#683): it waits, named, and nothing lands on it.
#[test]
fn producer_keys_that_dont_read_keep_a_seated_prs_seat() {
    let mut c = train_repo();
    seated_and_gating(&c);
    assert_eq!(joined(&c), 1);
    let dir = tempfile::tempdir().unwrap();
    c.config.evidence.as_mut().unwrap().producers = Some(dir.path().join("none.json"));
    c.config.read_files().unwrap();
    let reports = c.pass(jobs::now() + 1, false);
    let report = reports.iter().find(|r| r.pr == 3).unwrap();
    let next = report.next.as_ref().unwrap();
    assert!(
        next.degraded
            .iter()
            .any(|d| d.why.starts_with("producer keys don't read: ")),
        "{next:?}"
    );
    assert_eq!(joined(&c), 1, "{next:?}");
    assert_eq!(c.hub.count(Call::Land), 0);
}
