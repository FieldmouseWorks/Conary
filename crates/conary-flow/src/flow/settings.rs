//! The machine's settings ([`Settings`]): what the flow configuration's
//! `settings` holds, never selected by a PR's author.
use std::collections::{BTreeMap, BTreeSet};

use super::{Level, Recipe, SealKey, StallAfter};
use crate::account::{Account, Accounts};
use serde::{Deserialize, Serialize};

/// Machine settings, never selected by the PR's author. The defaults name no
/// machine, account, label or engine, and start no paid work: an unset one
/// leaves its step waiting, as an omitted plugin does. Each field's doc is
/// its description in the published schema ([`super::schema`]), and each
/// says whether it starts paid work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Whether PRs into the default branch land through the merge train.
    #[schemars(extend("x-spender" = true))]
    pub train: bool,
    /// The most changes one of the train's candidates holds. A red
    /// candidate of N changes with one culprit is bisected: it splits in
    /// two, each half runs the gate in turn, and the red half splits again
    /// until the culprit is red alone. A gate on GitHub Actions has each
    /// failure run once more before it counts as red, so every round costs
    /// three full gate runs, the red half's two and the green half's one:
    /// about 3·log2(N)+1 more runs after the first failure, one at a time,
    /// while the train waits. A bigger train saves gate runs while trunk
    /// stays green but costs more when it goes red, and the cost scales with
    /// the gate's length: a repo whose gate takes hours should consider a
    /// `train_size` of 2 or 3.
    #[schemars(extend("x-spender" = false))]
    pub train_size: std::num::NonZeroUsize,
    /// The account a fix job pushes as, a `{login, id}` matched by its id.
    /// Set, a push to the branch by anyone else stops that PR's fix job.
    #[schemars(extend("x-spender" = false))]
    pub job_login: Option<Account>,
    /// How many proofs may hold a slot at once. Zero, the default, runs
    /// none; `null` sets no limit.
    #[schemars(extend("x-spender" = true))]
    pub proof_slots: Option<u32>,
    /// Seconds a proof may run before it's stopped: the most its deadline,
    /// sized from its own history, may be, and its deadline while it has
    /// none. A proof's preparation has this deadline.
    #[schemars(extend("x-spender" = false))]
    pub proof_timeout: u64,
    /// Seconds a review, fix or judge job may run before it's stopped.
    #[schemars(extend("x-spender" = false))]
    pub job_timeout: u64,
    /// The author engines whose changes need a judge: not the engines that
    /// judge.
    #[schemars(extend("x-spender" = false))]
    pub judge_engines: BTreeSet<String>,
    /// The reviewers whose word a PR needs, by name. Each reads what the
    /// review authors post.
    #[schemars(extend("x-spender" = false))]
    pub reviewers: BTreeSet<String>,
    /// The protocol adapter used to ask `review_authors` for reviews, parse
    /// their verdicts and finding severities, and name their ledger check.
    /// Defaults to Conary's vendor-neutral `conary` marker protocol.
    #[schemars(extend("x-spender" = false))]
    pub review_adapter: super::ReviewAdapter,
    /// The accounts the reviewer posts as, each a `{login, id}` matched by
    /// its id: its summary comment and its reviews are read only from these.
    /// None set, no review counts.
    #[schemars(extend("x-spender" = false))]
    pub review_authors: Accounts,
    /// The accounts the flow posts as, each a `{login, id}` matched by its
    /// id: `settled_context` (`review-settled` by default), the train's status
    /// and its answers to findings are read only from these. None set, none
    /// of them counts.
    #[schemars(extend("x-spender" = false))]
    pub flow_authors: Accounts,
    /// The commit status context the flow posts and reads for landing
    /// settlement (defaults to `review-settled`). Must be non-empty without
    /// leading/trailing whitespace or control characters, and may not start
    /// with `conary/`.
    #[schemars(extend("x-spender" = false))]
    pub settled_context: String,
    /// The accounts whose sealed judge and dependency verdicts are read, each
    /// a `{login, id}` matched by its id.
    #[schemars(extend("x-spender" = false))]
    pub verdict_authors: Accounts,
    /// The key that seals a judge's verdict, as 64 lowercase hex digits.
    #[schemars(extend("x-spender" = false, "x-secret" = true))]
    pub judge_key: Option<SealKey>,
    /// A file holding `judge_key` instead, so the configuration needn't hold
    /// the secret: read each time the configuration loads, its surrounding
    /// whitespace ignored. Set this or `judge_key`, not both.
    #[schemars(extend("x-spender" = false))]
    pub judge_key_file: Option<std::path::PathBuf>,
    /// The key that seals a dependency sweep's verdict, as 64 lowercase hex
    /// digits.
    #[schemars(extend("x-spender" = false, "x-secret" = true))]
    pub major_key: Option<SealKey>,
    /// A file holding `major_key` instead, read as `judge_key_file` is. Set
    /// this or `major_key`, not both.
    #[schemars(extend("x-spender" = false))]
    pub major_key_file: Option<std::path::PathBuf>,
    /// Commit emails of the machine's own bots: a commit from one isn't a
    /// person's edit. A GitHub noreply address, `ID+LOGIN@users.noreply.github.com`,
    /// matches by its id, so a renamed bot's commits still do.
    #[schemars(extend("x-spender" = false))]
    pub bot_emails: BTreeSet<String>,
    /// Renovate's commit email, matched as `bot_emails` are. Unset, whether
    /// a person edited a Renovate PR is unknown.
    #[schemars(extend("x-spender" = false))]
    pub renovate_email: Option<String>,
    /// Renovate's account, a `{login, id}` matched by its id, whose comments
    /// say when a refresh may land.
    #[schemars(extend("x-spender" = false))]
    pub renovate_login: Option<Account>,
    /// The label that holds a PR.
    #[schemars(extend("x-spender" = false))]
    pub hold_label: String,
    /// The priority level each label gives the PR it's on. A PR with labels
    /// of more than one level takes the highest.
    #[schemars(extend("x-spender" = false))]
    pub priority_labels: BTreeMap<String, Level>,
    /// The priority level of a PR with none of `priority_labels`.
    #[schemars(extend("x-spender" = false))]
    pub default_priority: Level,
    /// The branch prefix identifying a fix for a red default branch in the
    /// repository itself (defaults to `conary/red-`).
    #[schemars(extend("x-spender" = false))]
    pub red_fix_branch: String,
    /// The label that hands a PR to its owner. None set, what the owner
    /// decides waits unlisted.
    #[schemars(extend("x-spender" = false))]
    pub owner_label: Option<String>,
    /// The label names put on a PR for each waiting stage, and taken off
    /// when the stage changes. The defaults name no person.
    #[schemars(extend("x-spender" = false))]
    pub stage_labels: super::StageLabels,
    /// The people whose approving review is the owner's permission, each a
    /// `{login, id}` matched by its id. None set, what the owner decides
    /// waits.
    #[schemars(extend("x-spender" = false))]
    pub people: Accounts,
    /// Whether a PR needs green CI to land outside the train.
    #[schemars(extend("x-spender" = false))]
    pub require_ci: bool,
    /// The machine's proofs, by check name: what each one runs. No proof
    /// takes `settled_context` or a `conary/` name, which are the flow's own.
    #[schemars(extend("x-spender" = true))]
    pub proofs: BTreeMap<String, Recipe>,
    /// The checks `evidence.require` names, as a read of a PR takes them
    /// from it ([`super::Config::settings`]): a run of one is its word only
    /// when it may attest it ([`crate::attest::may_attest`]), and a status
    /// of one is none. Empty with no evidence configured.
    #[serde(skip)]
    #[schemars(skip)]
    pub required: Vec<String>,
    /// The producer keys the machine trusts, read from `evidence.producers`
    /// each time the configuration loads ([`super::Config::load`]), as the
    /// seal key files are: never part of the file's own text. A proof's
    /// state is only what these producers sign ([`super::ci`]), and the
    /// landing gate counts only what they attest.
    #[serde(skip)]
    #[schemars(skip)]
    pub producers: ProducerKeys,
    /// Seconds a PR must sit unchanged before its review is posted.
    #[schemars(extend("x-spender" = false))]
    pub settle_delay: u64,
    /// Seconds of quiet on a PR before a fix is handed out.
    #[schemars(extend("x-spender" = false))]
    pub handoff_after: u64,
    /// Seconds of quiet before a fix is handed out on a PR a session is
    /// working.
    #[schemars(extend("x-spender" = false))]
    pub session_handoff_after: u64,
    /// Review rounds before a PR that still has findings goes past the limit:
    /// with a `job` plugin, to the stuck role. Not read when `review_shape`
    /// is `two_pass`, whose limit is two.
    #[schemars(extend("x-spender" = false))]
    pub rounds: u32,
    /// The share, in percent, of a PR's diff before its first fix round
    /// that its fix rounds may add before it goes to the stuck role. Unset,
    /// growth hands nothing over.
    #[schemars(extend("x-spender" = false))]
    pub fix_growth: Option<u32>,
    /// What an answered P2 or P3 finding a reviewer raises again, unchanged,
    /// does: `block`, the default, takes it as any finding (and, with a
    /// `job` plugin, hands the PR to the stuck role); `judge` has it block
    /// nothing, and the judge reads it.
    #[schemars(extend("x-spender" = false))]
    pub disputed_p2: super::Disputed,
    /// The review loop's shape: `rounds`, the default, reviews and fixes
    /// until the reviewers are clean or `rounds` rounds had findings, then
    /// asks a judge; `two_pass`, for a repository the machine's own reviewer
    /// reviews, takes one full review, a fix round, one review of that fix's
    /// diff and at most one more fix round, then goes on: a P0 or P1 the
    /// second review raised to the judge, anything lower to the PR's
    /// follow-up issue, which the flow files. Under `two_pass` no third
    /// review starts, `rounds` isn't read, and nothing waits on the owner
    /// for the round limit.
    #[schemars(extend("x-spender" = false))]
    pub review_shape: super::ReviewShape,
    /// Under `review_shape` `two_pass`, the least severe finding that starts
    /// a fix round: a review author's finding below it is listed once in the
    /// PR's follow-up issue and answered, never fixed in the PR. Read only
    /// under `two_pass`, so it may be set only there.
    #[schemars(extend("x-spender" = false))]
    pub review_blocks: conary_core::plugin::Severity,
    /// Seconds a PR may wait at one stage before it's overdue, by its
    /// priority level.
    #[schemars(extend("x-spender" = false))]
    pub stall_after: StallAfter,
    /// Seconds a held PR may wait before it's overdue.
    #[schemars(extend("x-spender" = false))]
    pub hold_stall_after: u64,
    /// Seconds a PR may wait in the train before it's overdue.
    #[schemars(extend("x-spender" = false))]
    pub train_stall_after: u64,
    /// Seconds Renovate is given to act after it's asked to rebase.
    #[schemars(extend("x-spender" = false))]
    pub renovate_run: u64,
    /// Whether dependency PRs wait on the machine's Renovate sweep.
    #[schemars(extend("x-spender" = true))]
    pub renovate_sweep: bool,
    /// Timing bounds of the machine's Renovate sweep while it refreshes a
    /// lock-file PR, used to size stall-clock grace.
    #[schemars(extend("x-spender" = false))]
    pub renovate_lock_wait: RenovateLockWait,
    /// Heavy checks started only once review is ready, through a dispatched
    /// workflow, and needed to land. Its `checks` say which start paid work.
    #[schemars(extend("x-spender" = false))]
    pub deferred: super::deferred::DeferredConfig,
}

impl Settings {
    pub fn machine(&self) -> BTreeSet<String> {
        self.proofs.keys().map(|name| name.to_lowercase()).collect()
    }
    pub fn proof_recipe(&self, name: &str) -> Option<(&String, &Recipe)> {
        self.proofs
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .min_by_key(|(_, recipe)| match recipe {
                Recipe::Build(_) => 0,
                Recipe::Run(_) => 1,
                Recipe::Job(_) => 2,
            })
    }
    pub fn recipe(&self, name: &str) -> Option<&Recipe> {
        self.proof_recipe(name).map(|(_, recipe)| recipe)
    }
    /// Each seal key given as a file (`judge_key_file`, `major_key_file`),
    /// read into its key. A key given both ways is refused, and so is a file
    /// that doesn't read or doesn't hold a key, without quoting what it holds.
    pub(crate) fn read_key_files(&mut self) -> Result<(), String> {
        for (name, key, file) in [
            ("judge_key", &mut self.judge_key, &self.judge_key_file),
            ("major_key", &mut self.major_key, &self.major_key_file),
        ] {
            let Some(file) = file else { continue };
            if key.is_some() {
                return Err(format!(
                    "settings.{name} and settings.{name}_file are both set: give one"
                ));
            }
            *key = Some(SealKey::read(file).map_err(|e| format!("settings.{name}_file: {e}"))?);
        }
        Ok(())
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            train: false,
            train_size: crate::train::DEFAULT_SIZE,
            job_login: None,
            proof_slots: Some(0),
            proof_timeout: 10800,
            job_timeout: 3600,
            judge_engines: BTreeSet::new(),
            reviewers: BTreeSet::from(["reviewer".into()]),
            review_adapter: super::ReviewAdapter::default(),
            review_authors: Accounts::default(),
            flow_authors: Accounts::default(),
            settled_context: super::SETTLED.into(),
            verdict_authors: Accounts::default(),
            judge_key: None,
            judge_key_file: None,
            major_key: None,
            major_key_file: None,
            bot_emails: BTreeSet::new(),
            renovate_email: None,
            renovate_login: None,
            hold_label: "hold".into(),
            priority_labels: BTreeMap::from([
                ("priority: high".into(), Level::High),
                ("priority: medium".into(), Level::Medium),
                ("priority: low".into(), Level::Low),
            ]),
            default_priority: Level::Medium,
            red_fix_branch: super::DEFAULT_RED_FIX_BRANCH.into(),
            owner_label: None,
            stage_labels: super::StageLabels::default(),
            people: Accounts::default(),
            require_ci: true,
            proofs: BTreeMap::new(),
            producers: Default::default(),
            required: Vec::new(),
            settle_delay: 300,
            handoff_after: 1800,
            session_handoff_after: 7200,
            rounds: 5,
            fix_growth: None,
            disputed_p2: super::Disputed::Block,
            review_shape: super::ReviewShape::Rounds,
            review_blocks: conary_core::plugin::Severity::P2,
            stall_after: StallAfter::default(),
            hold_stall_after: 28800,
            train_stall_after: 7200,
            renovate_run: 7200,
            renovate_sweep: false,
            renovate_lock_wait: RenovateLockWait::default(),
            deferred: Default::default(),
        }
    }
}

/// Timing bounds of the machine's Renovate sweep when refreshing a lock-file
/// PR (`lock_wait` in `renovate-sweep`), used to size stall-clock grace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RenovateLockWait {
    /// Event-queue spacing between two passes of the sweep, in seconds.
    #[schemars(extend("x-spender" = false))]
    pub event_gap: u64,
    /// Maximum seconds between scheduled passes of the sweep.
    #[schemars(extend("x-spender" = false))]
    pub pass: u64,
    /// Maximum refresh asks the sweep makes on one head.
    #[schemars(extend("x-spender" = false))]
    pub asks: u64,
    /// Seconds each refresh ask may stand before being retried.
    #[schemars(extend("x-spender" = false))]
    pub standing: u64,
    /// Maximum attempts to take a refresh ask back.
    #[schemars(extend("x-spender" = false))]
    pub releases: u64,
    /// Minimum seconds between attempts to take a refresh ask back.
    #[schemars(extend("x-spender" = false))]
    pub release_gap: u64,
}

impl Default for RenovateLockWait {
    fn default() -> Self {
        Self {
            event_gap: 20,
            pass: 3600,
            asks: 3,
            standing: 6 * 3600,
            releases: 3,
            release_gap: 600,
        }
    }
}

impl RenovateLockWait {
    /// Longest seconds from booking a sweep pass to its completion, given a
    /// `run`-second Renovate run ahead of it.
    pub fn interval(&self, run: u64) -> u64 {
        self.pass.saturating_add(self.event_gap).saturating_add(run)
    }

    /// Longest seconds from the sweep seeing a request to a job's push being
    /// safe.
    pub fn drain(&self, run: u64) -> u64 {
        self.releases
            .saturating_add(1)
            .saturating_mul(self.interval(run).max(self.release_gap))
            .saturating_add(run)
    }

    /// Full lock-file refresh recovery allowance in seconds when waiting for a
    /// release age.
    pub fn recovery(&self, run: u64) -> u64 {
        self.asks
            .saturating_mul(self.standing.saturating_add(self.interval(run)))
            .saturating_add(self.drain(run))
    }

    /// Stall-clock grace in seconds while `renovate-sweep` refreshes a
    /// lock-file PR.
    pub fn grace(&self, run: u64, release_wait: bool) -> u64 {
        if release_wait {
            self.recovery(run)
        } else {
            self.drain(run)
        }
    }
}

/// The producer keys the machine trusts ([`Settings::producers`]), or why
/// the file it names doesn't read. No file named trusts nobody. A file that
/// doesn't read stops only what needs a producer's word: a PR whose
/// decision does waits on it, named, and the landing gate refuses; the rest
/// of the pass goes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProducerKeys {
    Read(crate::attest::service::Producers),
    /// Why the named file doesn't read, by its kind: never what it holds.
    Unread(String),
}

impl Default for ProducerKeys {
    fn default() -> Self {
        Self::Read(Default::default())
    }
}

impl ProducerKeys {
    /// The keys, or why they don't read.
    pub fn keys(&self) -> Result<&crate::attest::service::Producers, &str> {
        match self {
            Self::Read(keys) => Ok(keys),
            Self::Unread(why) => Err(why),
        }
    }

    /// The keys `path` holds, or why they don't: the file named and not
    /// read, or not a producer keys file.
    pub(crate) fn read(path: &std::path::Path) -> Self {
        match std::fs::read(path) {
            Err(e) => Self::Unread(format!("the file can't be read ({})", e.kind())),
            Ok(bytes) => match crate::attest::service::Producers::parse(&bytes) {
                Ok(keys) => Self::Read(keys),
                Err(_) => Self::Unread("the file isn't a producer keys file".into()),
            },
        }
    }
}
