//! Unified local `cn flow status`: joins `flow.db` (`READONLY`) with
//! `ledger-index.db` (`READONLY`, or `conaryd` Unix socket if present,
//! degrading cleanly when unavailable) in milliseconds with zero GitHub API
//! calls, while preserving the existing switch/pause/hold output shape.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use conary_core::index::ReadOnlyLedgerIndex;
use conary_core::ledger::{Change, Train};
use conary_core::op::Repo;
use conary_core::policy::Class;
use serde::Serialize;

use super::jobs;
use super::mailbox::{self, Recovery};
use super::records;
use super::{Result, connect_readonly};
use crate::flow::{self, Config, Degradation, Failure, Record, Stage, Step, WaitOn};

/// Where ledger facts (class, raises, train seat/candidate/held-out) were read
/// from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerSource {
    Index,
    Socket,
    Unavailable,
}

/// Repository-level mailbox status and retry/rate-limit countdowns from
/// `flow.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MailboxStatus {
    pub pending: bool,
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<RecoveryCountdown>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limited: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limited_in_secs: Option<u64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub waits: BTreeMap<u64, u64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub failures: BTreeMap<u64, u32>,
}

/// Booked recovery retry after a failed pass, with countdown in seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecoveryCountdown {
    pub at: u64,
    pub attempts: u32,
    pub retry_in_secs: u64,
}

/// Repository-level merge train summary from the ledger index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrainStatus {
    pub seated_prs: Vec<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_flight: Option<TrainCandidateInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub red_alone: Vec<String>,
}

/// In-flight merge train candidate summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrainCandidateInfo {
    pub id: String,
    pub state: String,
    pub prs: Vec<u64>,
}

/// Per-PR merge train status: seat position, candidate membership, and held-out
/// reason if any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrTrainDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat_ahead: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_state: Option<String>,
    pub in_candidate: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held_out: Option<String>,
}

/// Active or recent worker job summary for a PR, including deadlines and wait
/// times.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrJobStatus {
    pub job_id: String,
    pub id: String,
    pub purpose: String,
    pub state: String,
    pub started_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    pub deadline: u64,
    pub effective_deadline: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_in_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_cap: Option<u64>,
    pub waited: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_since: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_secs: Option<u64>,
    pub posted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<String>,
    pub alive: bool,
}

/// Per-PR retry countdown from `record.memory` and `flow.db` mailbox waits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetryStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<Failure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub strikes: BTreeMap<String, u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mailbox_failures: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mailbox_wake_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mailbox_wake_in_secs: Option<u64>,
}

/// Last `review-settled` status observed or written for a PR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LastStatusInfo {
    pub head: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
}

/// Unified per-PR operational status from `flow.db` + ledger.
#[derive(Debug, Clone, Serialize)]
pub struct PrStatusDetail {
    pub pr: u64,
    pub open: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<Stage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<Step>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why_waiting: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_on: Option<WaitOn>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_until: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overdue_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<Class>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub raises: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub train: Option<PrTrainDetail>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<PrJobStatus>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub degraded: Vec<Degradation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_pass_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_status: Option<LastStatusInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_label_stage: Option<String>,
}

/// Unified local status returned by `cn flow status OWNER/REPO [PR]`.
/// Flattens [`flow::Status`] so existing switch/pause/hold/degraded/prs fields
/// are preserved verbatim.
#[derive(Debug, Serialize)]
pub struct UnifiedStatus {
    #[serde(flatten)]
    pub base: flow::Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_pass_at: Option<u64>,
    pub ledger_source: LedgerSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mailbox: Option<MailboxStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub train: Option<TrainStatus>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<PrStatusDetail>,
}

/// Inputs for reading unified local status with zero GitHub API calls.
pub struct Query<'a> {
    pub data: &'a Path,
    pub repo: &'a Repo,
    pub pr: Option<u64>,
    pub config: Option<&'a Config>,
    pub index_dir: Option<&'a Path>,
    pub socket: Option<&'a Path>,
    pub now: u64,
}

/// Reads unified local status from `flow.db` (`READONLY`) and
/// `ledger-index.db` (`READONLY`, falling back to `conaryd` socket if present
/// and degrading cleanly if unavailable).
pub fn inspect(q: &Query<'_>) -> Result<UnifiedStatus> {
    let base = flow::switches::status_for(q.data, q.repo, q.config, q.pr, q.now)
        .map_err(|e| super::FlowDbError::Refused(e.to_string()))?;
    let repo_key = q.repo.canonical();

    let db = connect_readonly(q.data)?;
    let (mailbox_state, raw_records, db_last_pass, db_conn) = match &db {
        Some((conn, version)) => {
            let mb = mailbox::load(conn)?;
            if *version >= 2 {
                let rows = records::load_rows(conn, &repo_key, q.pr)?;
                let last_pass = records::repo_last_pass_at(conn, &repo_key)?;
                (Some(mb), rows, last_pass, Some(conn))
            } else {
                (Some(mb), Vec::new(), None, None)
            }
        }
        None => (None, Vec::new(), None, None),
    };

    let mailbox = mailbox_state.as_ref().map(|s| {
        let recovery = s
            .recovery
            .get(&repo_key)
            .map(|r: &Recovery| RecoveryCountdown {
                at: r.at,
                attempts: r.attempts,
                retry_in_secs: r.at.saturating_sub(q.now),
            });
        let limited = s.limited.filter(|until| *until > q.now);
        MailboxStatus {
            pending: s.pending.contains(&repo_key),
            running: s.running.contains(&repo_key),
            recovery,
            limited,
            limited_in_secs: limited.map(|u| u.saturating_sub(q.now)),
            waits: s.waits.get(&repo_key).cloned().unwrap_or_default(),
            failures: s.failures.get(&repo_key).cloned().unwrap_or_default(),
        }
    });

    // Open ledger-index.db read-only (never blocks, locks, or rebuilds).
    let ro_index = q
        .index_dir
        .and_then(|dir| ReadOnlyLedgerIndex::open(dir).ok().flatten());
    let mut ledger_source = if ro_index.is_some() {
        LedgerSource::Index
    } else {
        LedgerSource::Unavailable
    };

    let ledger_train = ro_index
        .as_ref()
        .and_then(|idx| idx.train(q.repo).ok().flatten());
    let train = match (&ro_index, &ledger_train) {
        (Some(idx), Some(t)) => Some(build_train_status(idx, q.repo, t)),
        _ => None,
    };

    let mut details = Vec::with_capacity(raw_records.len());
    for raw in raw_records {
        let pr = raw.summary.pr;
        let parsed_record: Option<Record> = serde_json::from_str(&raw.record_json).ok();
        let decision = parsed_record
            .as_ref()
            .and_then(|r| r.decision.clone())
            .or_else(|| {
                raw.decision_json
                    .as_deref()
                    .and_then(|j| serde_json::from_str(j).ok())
            });

        let (change_opt, socket_info) = if let Some(idx) = &ro_index {
            (idx.by_pr(q.repo, pr).ok().flatten(), None)
        } else if let Some(sock) = q.socket {
            match query_socket_pr(sock, q.repo, pr) {
                Some(info) => {
                    ledger_source = LedgerSource::Socket;
                    (None, info)
                }
                None => (None, None),
            }
        } else {
            (None, None)
        };

        let mut raises: BTreeSet<String> = parsed_record
            .as_ref()
            .map(|r| r.memory.raised.clone())
            .unwrap_or_default();
        if let Some(c) = &change_opt {
            raises.extend(c.raised().iter().cloned());
        } else if let Some(info) = &socket_info {
            raises.extend(info.raises.iter().cloned());
        }
        let class = change_opt
            .as_ref()
            .and_then(|c| c.current.and_then(|rev| c.class_of(rev)).map(|cl| cl.class))
            .or_else(|| socket_info.as_ref().and_then(|info| info.class));

        let head = parsed_record
            .as_ref()
            .and_then(|r| (!r.memory.head.is_empty()).then(|| r.memory.head.clone()))
            .or_else(|| raw.summary.last_status_head.clone())
            .or_else(|| {
                change_opt
                    .as_ref()
                    .and_then(|c| c.current.and_then(|rev| c.revision(rev)))
                    .map(|r| r.head.to_string())
            })
            .or_else(|| socket_info.as_ref().and_then(|info| info.head.clone()));

        let pr_train = match (&ro_index, &ledger_train, &change_opt) {
            (Some(idx), Some(t), Some(c)) => build_pr_train(idx, t, c, head.as_deref()),
            _ => None,
        };

        let pr_jobs = match db_conn {
            Some(conn) => jobs::for_pr(conn, &repo_key, pr)?
                .into_iter()
                .map(|row| build_job_status(q.data, row, q.now))
                .collect(),
            None => Vec::new(),
        };

        let mut degraded: Vec<Degradation> = decision
            .as_ref()
            .map(|d| d.degraded.clone())
            .unwrap_or_default();
        for d in base.degraded.iter().filter(|d| d.pr == pr) {
            if !degraded
                .iter()
                .any(|existing| existing.what == d.degradation.what)
            {
                degraded.push(d.degradation.clone());
            }
        }

        let retry = build_retry(parsed_record.as_ref(), mailbox.as_ref(), pr, q.now);

        let last_status = raw
            .summary
            .last_status_head
            .clone()
            .map(|h| LastStatusInfo {
                head: h,
                settled: raw.summary.last_status_settled,
                stage: raw.summary.last_status_stage.clone(),
                desc: raw.summary.last_status_desc.clone(),
            });

        details.push(PrStatusDetail {
            pr,
            open: raw.summary.open,
            closed_at: raw.summary.closed_at,
            head,
            stage: decision.as_ref().map(|d| d.stage),
            step: decision.as_ref().map(|d| d.step.clone()),
            why_waiting: decision.as_ref().map(|d| d.description.clone()),
            wait_on: decision.as_ref().and_then(|d| d.wait_on),
            wait_until: decision.as_ref().and_then(|d| d.wait_until),
            overdue_at: decision.as_ref().and_then(|d| d.overdue_at),
            class,
            raises: raises.into_iter().collect(),
            train: pr_train,
            jobs: pr_jobs,
            degraded,
            retry,
            last_pass_at: raw.summary.last_pass_at,
            last_status,
            last_label_stage: raw.summary.last_label_stage,
        });
    }

    let last_pass_at = db_last_pass.or(base.read_at);
    Ok(UnifiedStatus {
        base,
        last_pass_at,
        ledger_source,
        mailbox,
        train,
        details,
    })
}

fn build_train_status(idx: &ReadOnlyLedgerIndex, repo: &Repo, train: &Train) -> TrainStatus {
    let seated_prs: Vec<u64> = train
        .joined()
        .iter()
        .filter_map(|m| idx.change(m.change).ok().flatten().map(|c| c.pr))
        .collect();
    let in_flight = train
        .in_flight()
        .and_then(|id| idx.candidate(id).ok().flatten())
        .map(|cand| TrainCandidateInfo {
            id: cand.id.to_string(),
            state: format!("{:?}", cand.state),
            prs: cand
                .changes
                .iter()
                .filter_map(|m| idx.change(m.change).ok().flatten().map(|c| c.pr))
                .collect(),
        });
    let red_alone = idx
        .red_alone(repo)
        .unwrap_or_default()
        .into_iter()
        .map(|id| id.to_string())
        .collect();
    TrainStatus {
        seated_prs,
        in_flight,
        red_alone,
    }
}

fn build_pr_train(
    idx: &ReadOnlyLedgerIndex,
    train: &Train,
    change: &Change,
    head: Option<&str>,
) -> Option<PrTrainDetail> {
    let held_out = change.current.and_then(|rev_id| {
        let rev = change.revision(rev_id)?;
        if head.is_some_and(|h| h != rev.head.as_str()) {
            return None;
        }
        train.held(change.id, rev_id).map(|h| format!("{h:?}"))
    });
    let seat = train
        .joined()
        .iter()
        .enumerate()
        .find(|(_, m)| m.change == change.id)
        .map(|(i, m)| {
            let seat_head = change.revision(m.revision).map(|r| r.head.to_string());
            (i as u32, seat_head)
        });
    let cand = train
        .in_flight()
        .and_then(|id| idx.candidate(id).ok().flatten());
    let in_candidate = cand
        .as_ref()
        .is_some_and(|c| c.changes.iter().any(|m| m.change == change.id));
    if seat.is_none() && held_out.is_none() && !in_candidate {
        return None;
    }
    Some(PrTrainDetail {
        seat_ahead: seat.as_ref().map(|(ahead, _)| *ahead),
        seat_head: seat.and_then(|(_, h)| h),
        candidate_id: cand.as_ref().map(|c| c.id.to_string()),
        candidate_state: cand.as_ref().map(|c| format!("{:?}", c.state)),
        in_candidate,
        held_out,
    })
}

fn build_job_status(data: &Path, row: jobs::JobRow, now: u64) -> PrJobStatus {
    let s = row.summary;
    let path = data
        .join("flow")
        .join(&s.repo)
        .join(format!("{}-{}.job", s.pr, s.seq));
    let alive = flow::jobs::running_flock_held(&path);
    let worker_alive = flow::jobs::worker_alive(&path);
    let active = s.ended_at.is_none();
    let waiting_since = (active && worker_alive)
        .then_some(s.waiting_since)
        .flatten();
    let wait = flow::jobs::Wait {
        waited: s.waited,
        waiting_since,
    };
    let (runs_out, max_wait) = flow::jobs::runs_out_for(s.deadline, s.wait_cap, &wait);
    let waiting_secs = waiting_since.map(|since| now.saturating_sub(since));
    let waited = match waiting_secs {
        Some(in_progress) => s.waited.saturating_add(in_progress).min(max_wait),
        None => s.waited,
    };
    let effective_deadline = if active {
        runs_out
    } else if s.state == "timed_out" && s.wait_cap.is_some_and(|cap| s.waited >= cap) {
        s.ended_at.unwrap_or(runs_out)
    } else {
        s.deadline.saturating_add(s.waited)
    };
    PrJobStatus {
        job_id: s.job_id,
        id: format!("{}-{}", s.pr, s.seq),
        purpose: s.purpose,
        state: s.state,
        started_at: s.started_at,
        ended_at: s.ended_at,
        deadline: s.deadline,
        effective_deadline,
        deadline_in_secs: active.then(|| effective_deadline.saturating_sub(now)),
        wait_cap: s.wait_cap,
        waited,
        waiting_since,
        waiting_secs,
        posted: s.posted,
        cancel_reason: s.cancel_reason,
        alive,
    }
}

fn build_retry(
    record: Option<&Record>,
    mailbox: Option<&MailboxStatus>,
    pr: u64,
    now: u64,
) -> Option<RetryStatus> {
    let mem_retry = record.and_then(|r| r.memory.retry);
    let retry_why = record.and_then(|r| r.memory.retry_why.clone());
    let strikes: BTreeMap<String, u32> = record
        .map(|r| {
            r.memory
                .strikes
                .iter()
                .map(|(k, v)| (format!("{k:?}"), *v))
                .collect()
        })
        .unwrap_or_default();
    let mailbox_failures = mailbox.and_then(|m| m.failures.get(&pr).copied());
    let mailbox_wake_at = mailbox.and_then(|m| m.waits.get(&pr).copied());
    if mem_retry.is_none()
        && strikes.is_empty()
        && mailbox_failures.is_none()
        && mailbox_wake_at.is_none()
    {
        return None;
    }
    Some(RetryStatus {
        kind: mem_retry.map(|(k, _)| k),
        at: mem_retry.map(|(_, at)| at),
        in_secs: mem_retry.map(|(_, at)| at.saturating_sub(now)),
        why: retry_why,
        strikes,
        mailbox_failures,
        mailbox_wake_at,
        mailbox_wake_in_secs: mailbox_wake_at.map(|at| at.saturating_sub(now)),
    })
}

#[derive(serde::Deserialize)]
struct SocketRevision {
    id: conary_core::RevisionId,
    head: conary_core::CommitId,
}

#[derive(serde::Deserialize)]
struct SocketChange {
    #[serde(default)]
    revisions: Vec<SocketRevision>,
    current: Option<conary_core::RevisionId>,
    #[serde(default)]
    classes: Vec<conary_core::ledger::Classed>,
}

#[derive(serde::Deserialize)]
struct SocketRpcResponse {
    result: Option<serde_json::Value>,
    error: Option<serde_json::Value>,
}

struct SocketChangeInfo {
    class: Option<Class>,
    raises: Vec<String>,
    head: Option<String>,
}

/// Best-effort single JSON-RPC `change.get` call to `conaryd`'s Unix socket
/// when `ledger-index.db` isn't directly readable. Returns:
/// - `None` if the socket is unreachable or returned a malformed/error reply,
/// - `Some(None)` if `conaryd` answered `result: null` (PR not yet in ledger),
/// - `Some(Some(info))` parsed from the real serialized `conary_core::ledger::Change`.
fn query_socket_pr(socket: &Path, repo: &Repo, pr: u64) -> Option<Option<SocketChangeInfo>> {
    let mut stream = UnixStream::connect(socket).ok()?;
    let timeout = Duration::from_millis(250);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "change.get",
        "params": { "repo": repo.to_string(), "pr": pr }
    });
    writeln!(stream, "{req}").ok()?;
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut line).ok()?;
    let resp: SocketRpcResponse = serde_json::from_str(&line).ok()?;
    if resp.error.is_some() {
        return None;
    }
    let result = resp.result?;
    if result.is_null() {
        return Some(None);
    }
    let change: SocketChange = serde_json::from_value(result).ok()?;
    let class = change
        .current
        .and_then(|rev| change.classes.iter().rev().find(|c| c.revision == rev))
        .map(|cl| cl.class);
    let raises = conary_core::policy::raises(
        change
            .classes
            .iter()
            .flat_map(|k| &k.raised)
            .map(String::as_str),
    );
    let head = change
        .current
        .and_then(|rev| change.revisions.iter().find(|r| r.id == rev))
        .map(|r| r.head.to_string());
    Some(Some(SocketChangeInfo {
        class,
        raises,
        head,
    }))
}
