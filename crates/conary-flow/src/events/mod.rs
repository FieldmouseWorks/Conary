//! Authenticated event ingress and durable, coalesced flow work, kept in
//! the data directory's `flow.db` ([`store`]).
mod queue;
mod runtime;
pub mod store;
use crate::flow::persist::Result;
pub use queue::{Panicked, Queue, Ran, Recovery, Work};
use ring::hmac;
pub use runtime::{Connect, FlowConfig, Live, Runtime};
pub(crate) use runtime::{repo_names, repos};
use rusqlite::Connection;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;
use store::{Open, deliveries, mailbox};

pub const MAX_BODY: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kick {
    pub repo: String,
    pub pr: Option<u64>,
}

#[derive(Clone, Copy)]
enum Target {
    Pull,
    Issue,
    Check(&'static str),
    Repository,
    /// A job leaving the queue for a runner: the one event GitHub sends as
    /// a check's run starts, which starts its stall clock.
    Started,
    DefaultPush,
}
// The sole event-to-kick table. PR label actions arrive as pull_request events;
// GitHub's label event describes label definitions, not attachment to a PR.
const EVENTS: &[(&str, Target)] = &[
    ("pull_request", Target::Pull),
    ("pull_request_review", Target::Pull),
    ("pull_request_review_comment", Target::Pull),
    ("pull_request_review_thread", Target::Pull),
    ("issue_comment", Target::Issue),
    ("check_suite", Target::Check("check_suite")),
    ("check_run", Target::Check("check_run")),
    // A run finishing on a train's candidate, which belongs to no PR, kicks
    // the repo: its pass steps the train.
    ("workflow_run", Target::Check("workflow_run")),
    ("status", Target::Repository),
    ("workflow_job", Target::Started),
    ("push", Target::DefaultPush),
];

/// The GitHub webhook event names this receiver handles, generated from
/// `EVENTS` so hosts can hold their hook configuration to the table itself.
pub fn hook_events() -> impl Iterator<Item = &'static str> {
    EVENTS.iter().map(|(name, _)| *name)
}

pub fn kicks(event: &str, body: &Value, repos: &BTreeSet<String>) -> Vec<Kick> {
    let Some(repo) = body["repository"]["full_name"].as_str() else {
        return vec![];
    };
    let repo = repo.to_lowercase();
    if !repos.contains(&repo) {
        return vec![];
    }
    let Some((_, target)) = EVENTS.iter().find(|(name, _)| *name == event) else {
        return vec![];
    };
    let numbers: Vec<Option<u64>> = match target {
        Target::Pull => body["pull_request"]["number"]
            .as_u64()
            .map(Some)
            .into_iter()
            .collect(),
        Target::Issue if body["issue"]["pull_request"].is_object() => body["issue"]["number"]
            .as_u64()
            .map(Some)
            .into_iter()
            .collect(),
        Target::Issue => vec![],
        Target::Check(field) => {
            let prs: Vec<_> = body[*field]["pull_requests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["number"].as_u64().map(Some))
                .collect();
            // Fork checks can have an empty PR list. Read the repo to correlate heads.
            if prs.is_empty() { vec![None] } else { prs }
        }
        Target::Repository => vec![None],
        // Its queuing and its finish come as check runs already.
        Target::Started if body["action"].as_str() == Some("in_progress") => vec![None],
        Target::Started => vec![],
        Target::DefaultPush => {
            let default = body["repository"]["default_branch"].as_str();
            if default
                .is_some_and(|b| body["ref"].as_str() == Some(format!("refs/heads/{b}").as_str()))
            {
                vec![None]
            } else {
                vec![]
            }
        }
    };
    numbers
        .into_iter()
        .map(|pr| Kick {
            repo: repo.clone(),
            pr,
        })
        .collect()
}

/// Verifies before decoding JSON, looking at repository fields or touching work.
/// ring's HMAC verifier compares tags in constant time.
pub fn verified(secret: &[u8], signature: Option<&str>, body: &[u8]) -> bool {
    let Some(hex) = signature.and_then(|s| s.strip_prefix("sha256=")) else {
        return false;
    };
    if hex.len() != 64 {
        return false;
    }
    let mut tag = [0; 32];
    for (i, pair) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let digit = |b: u8| match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        };
        let (Some(a), Some(b)) = (digit(pair[0]), digit(pair[1])) else {
            return false;
        };
        tag[i] = a * 16 + b;
    }
    hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, secret), body, &tag).is_ok()
}

/// Where a receiver reads the repositories it takes events for, at each
/// delivery: conaryd's is [`Live::repos`], so a change to the list takes
/// effect at the next one.
pub type Listed = Box<dyn Fn() -> Result<Vec<String>> + Send>;

pub struct Receiver {
    secret: Vec<u8>,
    repos: Listed,
    db: Connection,
    /// Deliveries to record before expired ones are next pruned, by the
    /// clock deliveries are taken at: none as it opens, so its first
    /// delivery prunes.
    until_prune: u32,
}
impl Receiver {
    /// The listener for the flow whose data directory is `data`: its
    /// `flow.db` made there when it's missing, with what came before it
    /// imported.
    pub fn open(secret: Vec<u8>, repos: Listed, data: &Path) -> Result<Self> {
        if secret.is_empty() {
            return Err("webhook secret is empty".into());
        }
        Ok(Self {
            secret,
            repos,
            db: store::connect(data, Open::Create)?,
            until_prune: 0,
        })
    }
    /// Only fixed status codes escape ingress; payloads and credentials never do.
    /// A delivery is recorded in the transaction that queues its kicks, so
    /// it's recorded if and only if they are.
    pub fn receive(
        &mut self,
        signature: Option<&str>,
        delivery: &str,
        event: &str,
        body: &[u8],
        now: u64,
        queue: &Queue,
    ) -> u16 {
        if body.len() > MAX_BODY {
            return 413;
        }
        if !verified(&self.secret, signature, body) {
            return 401;
        }
        if delivery.is_empty() || delivery.len() > 256 {
            return 400;
        }
        match deliveries::seen(&self.db, delivery, now) {
            Ok(true) => return 202,
            Ok(false) => {}
            Err(_) => return 503,
        }
        let Ok(value) = serde_json::from_slice::<Value>(body) else {
            return 400;
        };
        let Ok(repos) = (self.repos)() else {
            return 503;
        };
        let repos = repos.into_iter().map(|r| r.to_lowercase()).collect();
        let kicks = kicks(event, &value, &repos);
        let status = value["id"].as_u64().filter(|_| event == "status");
        let recorded = deliveries::deliver(&mut self.db, delivery, now, |conn| {
            for kick in &kicks {
                match status {
                    Some(id) => mailbox::status(conn, &kick.repo, id)?,
                    None => mailbox::kick(conn, &kick.repo)?,
                }
            }
            Ok(())
        });
        match recorded {
            Ok(true) => {
                queue.changed();
                if self.until_prune == 0 {
                    self.until_prune = deliveries::PRUNE_EVERY;
                    // Only upkeep: the next batch tries again.
                    _ = deliveries::prune(&self.db, now);
                }
                self.until_prune -= 1;
                202
            }
            Ok(false) => 202,
            Err(_) => 503,
        }
    }
}

impl Drop for Receiver {
    /// Dropped, it moves the write-ahead log into the database and
    /// truncates it. Only upkeep: it fails nothing. conaryd stopped by
    /// SIGTERM or SIGINT drops it once the deliveries it took are answered;
    /// one killed outright leaves what it committed in the log, read at the
    /// next open.
    fn drop(&mut self) {
        _ = store::checkpoint(&self.db);
    }
}
