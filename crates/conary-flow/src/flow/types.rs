use std::collections::{BTreeMap, BTreeSet};

use super::{FixClaim, Level, ProofData, ProofPlan, Rank, Settings, TrainState, Unposted};
use conary_core::policy::Classified;
use serde::{Deserialize, Serialize};

/// Keys from burrow's stages.py, including its null stage.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Stage {
    Review,
    Fix,
    Ci,
    ProofSlot,
    Proof,
    ReleaseAge,
    Train,
    Merge,
    Owner,
    Base,
    #[default]
    #[serde(untagged)]
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Merge {
    Ready,
    Update,
    Conflict,
    Unknown,
    Refused,
}

impl Merge {
    /// Every mergeStateStatus, and a fail-closed answer for a new value.
    pub fn from_github(s: &str) -> Self {
        match s {
            "CLEAN" | "HAS_HOOKS" | "UNSTABLE" | "BLOCKED" => Self::Ready,
            "BEHIND" => Self::Update,
            "DIRTY" => Self::Conflict,
            "UNKNOWN" | "DRAFT" => Self::Unknown,
            _ => Self::Refused,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ci {
    None,
    Green,
    Pending,
    Uncertain,
    Red,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub state: Ci,
    /// Where its GitHub run stands, for the stall clock of a wait on CI.
    pub run: Place,
}

/// Where a pending check's GitHub run stands. Only a run GitHub says is
/// queued for a runner keeps the stall clock of a wait on CI from starting:
/// that time is capacity, never a stall ([`super::ci::clock`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Place {
    /// Not a run known to be queued or started: a commit status, a finished
    /// run, a pending the flow names itself, or a run GitHub gave no start
    /// for. The wait's own clock runs.
    #[default]
    Unplaced,
    /// Queued for a runner, since the time GitHub gave it, when it did.
    Queued(Option<u64>),
    /// Started on a runner then.
    Started(u64),
    /// Pending only until the PR's other checks finish: a job that finished
    /// in a workflow run still going, or a machine proof waiting for CI.
    Behind,
}

/// Scope of a verdict. Description and base are as much its input as head.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct Revision {
    pub head: String,
    pub base: String,
    pub description: String,
}

/// What a reviewer last said of a PR's head.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    /// A review of the head is under way.
    Running,
    Clean,
    Findings,
}

/// What a reviewer said of the PR as it is now, from its own posts on it
/// ([`super::reviews`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reviewer {
    /// What it last said of this head; None before it says anything.
    pub verdict: Option<Verdict>,
    /// When it said it, in Unix seconds (0 with nothing).
    pub at: u64,
    /// The body of the post its verdict came from, so a post rewritten
    /// since the decision changes its scope (`scope::current`).
    pub source: Option<String>,
    /// Its reviews of the PR that had findings, at any head: each a round.
    pub rounds: u32,
    /// Those of its rounds GitHub gave an id and a commit, in GitHub's
    /// order: which round raised a thread, and what each one read.
    pub raised: Vec<Round>,
    /// Whether the PR was retargeted or its description edited at or after
    /// its head's push (or at all, when the push time isn't known): the
    /// reviewer's word binds only the commit, so it can't settle the PR
    /// alone.
    pub changed: bool,
}

/// One of a reviewer's reviews with findings: GitHub's id for the review,
/// and the commit it read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Round {
    pub review: u64,
    pub head: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Kind {
    Findings,
    Red,
    JudgeFailure,
    /// Repair the PR description without changing its head.
    Description,
    Conflict,
    Judge,
    Proof,
    /// The stuck role's job ([`super::stuck`]), which may push to the branch.
    Stuck,
}

impl Kind {
    pub fn fixes_branch(self) -> bool {
        matches!(
            self,
            Self::Findings
                | Self::Red
                | Self::JudgeFailure
                | Self::Description
                | Self::Conflict
                | Self::Stuck
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobState {
    Queued,
    Running,
    Unknown,
    Done,
    /// A judge's job, done, whose sealed issuance was read, or a fix's whose
    /// answers went up: its answer came, whether or not it still speaks for
    /// the revision.
    Answered,
    Broken,
}

impl JobState {
    pub fn live(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Unknown)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub revision: Revision,
    pub state: JobState,
    pub started: u64,
    pub repeated: bool,
}

pub use conary_core::plugin::{Judgment, Trigger};

/// Per revision: the highest authenticated judge generation, and its verdict
/// with any provenance (`None` when that generation's words conflict).
pub type JudgeIssuance = BTreeMap<Revision, (u64, Option<JudgeResult>)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    pub revision: Revision,
    pub verdict: Judgment,
    pub provenance: Option<conary_core::plugin::Provenance>,
    /// What it was judged on. Only a v3 issuance carries it.
    pub basis: Option<Basis>,
}

/// What a judgment was judged on: the reasons the flow asked for it, in the
/// contract's words, and the digest of the discussion it read: its
/// `flow::judging_context`, or the login digest for one asked before that
/// ([`super::Discussion`]). Sealed in the issuance and bound by its receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Basis {
    pub why: Vec<Trigger>,
    pub context: String,
}
impl Basis {
    /// As a judge request must say it: a nonempty, unique `why`, and a
    /// context that is a sha256 digest in lowercase hex.
    pub fn valid(&self) -> bool {
        !self.why.is_empty()
            && self
                .why
                .iter()
                .enumerate()
                .all(|(i, w)| !self.why[..i].contains(w))
            && self.context.len() == 64
            && self
                .context
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }
}

/// Old saved issuances are plain verdicts. New ones retain their provenance,
/// and from v3 what they were judged on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JudgeResult {
    Recorded {
        verdict: Judgment,
        provenance: conary_core::plugin::Provenance,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        basis: Option<Basis>,
    },
    Legacy(Judgment),
}
impl Judged {
    pub(super) fn result(&self) -> JudgeResult {
        match &self.provenance {
            Some(provenance) => JudgeResult::Recorded {
                verdict: self.verdict,
                provenance: provenance.clone(),
                basis: self.basis.clone(),
            },
            None => JudgeResult::Legacy(self.verdict),
        }
    }
    pub(super) fn from_result(revision: Revision, result: JudgeResult) -> Self {
        match result {
            JudgeResult::Recorded {
                verdict,
                provenance,
                basis,
            } => Self {
                revision,
                verdict,
                provenance: Some(provenance),
                basis,
            },
            JudgeResult::Legacy(verdict) => Self {
                revision,
                verdict,
                provenance: None,
                basis: None,
            },
        }
    }
    /// A judge plugin's answer for `revision`; other answers are not judgments.
    pub fn from_answer(revision: Revision, answer: &conary_core::plugin::Answer) -> Option<Self> {
        match answer {
            conary_core::plugin::Answer::Judge { verdict, .. } => Some(Self {
                revision,
                verdict: *verdict,
                provenance: None,
                basis: None,
            }),
            _ => None,
        }
    }
    /// Whether this judgment still speaks for the PR: it was judged for
    /// every reason in `required` and on `discussion` as it is now, in the
    /// form its context was asked in ([`super::Discussion::digests`]).
    /// `asked` holds because a judgment already exists here, so no judgment
    /// must have been asked for it. An issuance that doesn't say what it was
    /// judged on never covers.
    pub fn covers(&self, required: &[Trigger], discussion: &super::Discussion) -> bool {
        let Some(basis) = &self.basis else {
            return false;
        };
        discussion.digests(&basis.context)
            && required
                .iter()
                .filter(|t| **t != Trigger::Asked)
                .all(|t| basis.why.contains(t))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dependency {
    Minor,
    Major,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Major {
    Cleared,
    Held,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Proof {
    #[default]
    NotNeeded,
    Needed,
    InLine(u32),
    Running,
    Passed,
    Failed,
    /// Verdict is stored locally, but still needs posting to GitHub.
    Unposted,
}

/// A proof's identity includes what runs, not just its status name.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
pub enum Recipe {
    /// Builds this flake attribute.
    Build(String),
    /// Runs this program with these arguments.
    Run(Vec<String>),
    /// A check a model runs: no proof plugin is sent it, and it waits.
    Job(String),
}

/// A review thread as GitHub shows it: whether it's resolved, the file and
/// line it's on (the line it was opened on, once outdated; none for a
/// thread on a whole file), and its comments in order. Its comments, not
/// whether it's resolved or where, are part of what a judge reads
/// ([`super::judging_context`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewThread {
    pub resolved: bool,
    pub path: String,
    pub line: Option<u64>,
    pub comments: Vec<ThreadComment>,
    /// The GitHub review its first comment was posted in, by its id: the
    /// review round that raised it ([`Reviewer::raised`]). None for a
    /// comment posted outside a review.
    pub review: Option<u64>,
}

/// One comment on a review thread, or a review's body: who wrote it (`None`
/// for a deleted account) and what it says now, edits included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadComment {
    pub author: Option<crate::api::User>,
    pub body: String,
}

/// All the facts read once for a pass. Local service answers, jobs and proofs
/// are supplied by the caller after [`super::read`]. The pass executor supplies these observations.
#[derive(Debug, Clone)]
pub struct Facts {
    pub repo: conary_core::op::Repo,
    pub title: String,
    pub description: String,
    pub branch: String,
    pub number: u64,
    pub revision: Revision,
    pub default_branch: String,
    pub base_tip: Option<String>,
    pub open: bool,
    pub draft: bool,
    /// The GitHub account that opened the PR.
    pub opened_by: crate::api::User,
    pub trusted: bool,
    /// Its head was put there by an App ([`super::review::by_app`]): the
    /// review connector reviews no such head unasked, so the flow asks at
    /// once.
    pub head_by_app: bool,
    pub complete: bool,
    pub labels: BTreeSet<String>,
    /// Who put the owner label on, by its newest `labeled` event: read
    /// only while it's on and not the flow's own ([`super::approval::labeller`]),
    /// and `None` when it wasn't read or couldn't be told.
    pub labelled_by: Option<super::Labeller>,
    pub merging: Merge,
    pub checks: Vec<Check>,
    /// Check suites on the head from the snapshot, by suite id.
    pub suites: BTreeMap<u64, super::Suite>,
    /// Effective check runs on the head, after scope/replacement selection.
    pub effective_runs: Vec<crate::api::CheckRun>,
    /// Whether single-attempt attestation cohesion forbids partial reruns.
    pub rerun_policy: super::RerunPolicy,
    /// Completed failed checks whose attestation contract says they could not
    /// judge the PR (uncertain `negative` or attested gate `error`).
    pub uncertain: Vec<super::UncertainCheck>,
    /// Failed check runs on the head whose annotations say only that their
    /// runner went away: uncertain, never the change's red.
    pub lost: Vec<crate::api::CheckRun>,
    /// Each cancelled check run nothing replaced that GitHub has a way to
    /// run again, by that way, with the checks it brings back.
    pub stopped: BTreeMap<super::Recovery, Vec<String>>,
    /// Each check run that timed out GitHub has a way to run again, the
    /// same way.
    pub timed_out: BTreeMap<super::Recovery, Vec<String>>,
    pub has_ci: bool,
    /// The `state` of the head's newest `review-settled` status on GitHub when
    /// written by one of `settings.flow_authors`, read with its checks.
    pub settled_state: Option<String>,
    /// Settlement status contexts previously written or tracked by the flow on
    /// this head ([`Record::settlement_contexts`]), excluded from ordinary CI
    /// when authored by `settings.flow_authors`.
    pub prior_settled: BTreeSet<String>,
    pub open_threads: u32,
    pub changes_requested: bool,
    pub owner_approved: bool,
    pub reviewers: BTreeMap<String, Reviewer>,
    pub judgment: Option<Judged>,
    /// Why the flow's own judge answered `owner` on this revision, from its
    /// worker's answer. None for a verdict only a mark on the PR carries.
    pub judge_reason: Option<String>,
    pub judgment_generation: Option<u64>,
    /// Every other revision's judge issuance GitHub shows, at its latest
    /// generation, whether or not it may carry: what the flow joins to the
    /// ones it remembers ([`super::carry::resolve`]).
    pub other_judgments: JudgeIssuance,
    /// The judgment of an earlier head this head carries, when no judgment
    /// of this head under its base is known ([`super::carry`]).
    pub carried: Option<super::carry::Carried>,
    pub major_generation: Option<u64>,
    pub jobs: BTreeMap<Kind, Job>,
    pub claims: Vec<FixClaim>,
    pub stopped_jobs: BTreeSet<String>,
    /// The ids of this PR's workers that haven't answered: the work a pause
    /// or a hold stops.
    pub working: BTreeSet<String>,
    /// This PR's workers whose answers are there and don't read
    /// ([`super::degraded`]): each is taken as still running, and while
    /// any is, nothing is granted. And the machine's producer keys, when
    /// this PR's decision needs them and they don't read
    /// ([`super::evidence::unread_keys`]).
    pub unreadable: Vec<super::Degradation>,
    /// The reads of GitHub this decision went on past, failed or stopped
    /// short ([`super::degraded`]), each holding what it was for failed,
    /// and those that answered.
    pub reads: super::degraded::Reads,
    /// The repository's pause, when one covers this PR, read right before
    /// this decision.
    pub paused: Option<super::pause::Pause>,
    /// Who put each head on the branch, by its head commit, as GitHub's
    /// activity says ([`super::read::Read::pushes`]).
    pub pushes: BTreeMap<String, crate::api::User>,
    /// Every review thread on GitHub, by its id.
    pub threads: BTreeMap<String, ReviewThread>,
    /// The review bodies a judge reads ([`super::review_bodies`]), by review id.
    pub review_bodies: BTreeMap<u64, ThreadComment>,
    /// What each finished judge job on this revision was asked to judge on,
    /// by job id: `None` for a request from before the flow said.
    pub judge_requests: BTreeMap<String, Option<Basis>>,
    pub proof: Proof,
    pub proof_data: ProofData,
    pub settings: Settings,
    pub classified: Classified,
    pub authorship_known: bool,
    pub needs_judge: bool,
    /// Who wrote the head, for a judge to be independent of
    /// ([`super::history::author`]), or why no one author is known.
    pub author: std::result::Result<conary_core::plugin::Identity, String>,
    pub judge_asked: bool,
    pub dependency: Option<Dependency>,
    pub renovate: bool,
    pub bot_edited: Option<bool>,
    pub gate_edited: bool,
    pub major: Option<Major>,
    pub release_at: Option<u64>,
    pub rebase_requested: bool,
    pub rebase_removed: Vec<u64>,
    pub timeline_cut_at: Option<u64>,
    pub stacked_on: Option<u64>,
    pub open_prs: BTreeSet<u64>,
    /// Where each open PR stands in line for a proof slot.
    pub queue: BTreeMap<u64, Rank>,
    /// Whether it's a fix for its repository's red default branch
    /// ([`super::red_fix`]).
    pub red_fix: bool,
    pub base_held: bool,
    pub queued_merge: bool,
    pub train: TrainState,
    /// Whether merging into the current base would change nothing. None is
    /// unknown, never permission to land.
    pub empty: Option<bool>,
    pub updated_at: u64,
    pub created_at: Option<u64>,
    pub last_reply_at: u64,
    pub session: bool,
    /// Whether a `job` plugin is configured, which serves the stuck role:
    /// without one, no loop or stall is handed to it ([`super::stuck`]).
    pub stuck_role: bool,
    /// Lines its diff adds and deletes, as GitHub counts them. None when
    /// GitHub didn't say.
    pub diff: Option<u64>,
    /// The follow-up issue the stuck role's job named, when one did.
    pub followup: Option<String>,
    /// The failed effect from the preceding execution, if any. Decisions
    /// never optimistically record an effect as having succeeded.
    pub failed: Option<Failure>,
    /// What that failed effect said.
    pub failed_why: Option<String>,
    pub succeeded: BTreeSet<Failure>,
    /// The deferred dispatches this controller owns, from its record.
    pub dispatches: Vec<super::deferred::Dispatch>,
    /// Where each configured deferred check stands for this head.
    pub deferred: BTreeMap<String, super::deferred::Deferral>,
    /// Dispatch ids of owned runs to cancel.
    pub deferred_stale: Vec<String>,
    /// Dispatch ids of owned runs still going that nothing has asked to stop: what
    /// a pause or a hold stops.
    pub deferred_running: Vec<String>,
    /// Owned current-head failures and their producer diagnostics.
    pub deferred_failures: BTreeMap<String, super::deferred::DeferredFailure>,
    /// When the owned dispatches next need a look.
    pub deferred_wake: Option<u64>,
}
impl Facts {
    /// This PR's place in line, by its own labels and age.
    pub fn rank(&self) -> Rank {
        Rank::new(
            &self.settings,
            self.labels.iter().map(String::as_str),
            self.red_fix,
            self.created_at,
            self.number,
        )
    }
    /// The [`super::Discussion`] this read saw on GitHub: what a judge asked
    /// now reads, and what a pass or owner verdict must have read to count.
    /// [`super::Discussion::read`] reads the same.
    pub fn discussion(&self) -> super::Discussion {
        super::Discussion::new(&self.threads, &self.review_bodies)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Failure {
    Status,
    Update,
    Merge,
    Empty,
    Close,
    Mergeable,
    Job,
    Build,
    Eval,
    Post,
    Answer,
    Lost,
    Stop,
    Deferred,
    /// Asking GitHub to run a check again.
    Rerun,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wait {
    pub head: String,
    pub base: String,
    pub stage: Stage,
    pub description: String,
    pub failure: Option<Failure>,
    pub since: u64,
    /// When it's overdue: `u64::MAX` while every check it waits on is
    /// queued for a runner, whose clock hasn't started.
    pub due: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    pub head: String,
    pub raised: BTreeSet<String>,
    /// Authenticated issuance high-water marks, including same-generation conflicts.
    #[serde(with = "super::persist::judge_issuance")]
    pub judge_issuance: JudgeIssuance,
    #[serde(with = "super::persist::pairs")]
    pub major_issuance: BTreeMap<Revision, (u64, Option<Major>)>,
    pub seen: u64,
    pub no_checks_since: Option<u64>,
    pub update_requested: Option<(String, u64)>,
    #[serde(with = "super::persist::pairs")]
    pub strikes: BTreeMap<Failure, u32>,
    pub retry: Option<(Failure, u64)>,
    /// What the failed effect `retry` waits to try again said, shown while
    /// it waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_why: Option<String>,
    /// The head the reviewer was last asked to look at, and when: asked
    /// again for the same head only an hour later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<(String, u64)>,
    /// The head the reviewer was first asked to look at, and when: the clock
    /// [`super::review::LOST`] runs on, which asking again doesn't restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_asked: Option<(String, u64)>,
    #[serde(with = "super::persist::pairs")]
    pub handed: BTreeMap<Kind, Revision>,
    pub lost_jobs: BTreeSet<String>,
    #[serde(with = "super::persist::pairs")]
    pub unanswered: BTreeMap<(Kind, Revision), BTreeSet<String>>,
    #[serde(with = "super::persist::pairs")]
    pub broken_jobs: BTreeMap<String, u64>,
    /// When the head's latest `Failure::Lost` strike was counted: a finished
    /// job clears the head's broken-job strikes only if it started after this,
    /// so a stale finished job first counted later never clears strikes it
    /// predates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lost_at: Option<u64>,
    pub answered_jobs: BTreeSet<String>,
    /// Judge jobs an authenticated issuance answered. Once answered, a job
    /// stays answered whatever is read later: a removed comment, a newer
    /// generation or a restart never makes it live or unanswered again.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub answered_judges: BTreeSet<String>,
    pub stopping: BTreeSet<String>,
    pub retired_jobs: BTreeSet<String>,
    #[serde(with = "super::persist::pairs")]
    pub unposted: BTreeMap<Kind, (String, Unposted)>,
    #[serde(with = "super::persist::pairs")]
    pub push_looks: BTreeMap<(String, String), (u32, u64)>,
    pub wait: Option<Wait>,
    /// Every recovery asked for on this head, and GitHub's answer
    /// ([`super::recover`]): each asked for once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovered: Vec<super::Recovered>,
    /// The owner requests open for this PR, one for each key
    /// ([`super::approval::ask`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner: Vec<super::Request>,
    /// The flow put the owner label on, and no pass has read it off since:
    /// its own listing, never a person's door.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub labelled: bool,
    /// Each handoff to the stuck role ([`super::stuck`]): a loop's once for
    /// the PR, a stall's once for its head and stage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stuck: Vec<super::Handoff>,
    /// The diff's size when its first fix round was handed: what fix
    /// growth is measured against, across every head after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<u64>,
    /// The PR's one follow-up issue, as the stuck role's job named it or
    /// the flow filed it ([`super::followup`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub followup: Option<String>,
    /// The head whose open findings the flow conceded to the judge
    /// ([`super::stuck::concede`]): no review round follows on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conceded: Option<String>,
    /// What conceding has sent so far that GitHub acknowledged.
    #[serde(default, skip_serializing_if = "super::jobs::Sent::is_empty")]
    pub concessions: super::jobs::Sent,
    /// The reviewer's rounds with findings, by GitHub's review id, a fix
    /// round was handed for: under a two-pass review, one handed for a
    /// round past the first is the last ([`super::passes::exhausted`]).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub fix_rounds: BTreeSet<u64>,
    /// The review threads a fix answered without fixing, under a two-pass
    /// review: saved before its answers resolve them, since GitHub keeps
    /// only the answer's words.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unfixed: BTreeSet<String>,
    /// The heads a two-pass review's fix rounds left, each from a head a
    /// review read or another of these: past the cap, the only heads no
    /// review read that may go on without a judge
    /// ([`super::passes::unread`]).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub fix_heads: BTreeSet<String>,
    /// What listing findings in the follow-up issue has sent so far that
    /// GitHub acknowledged ([`super::followup`]).
    #[serde(default, skip_serializing_if = "super::jobs::Sent::is_empty")]
    pub listings: super::jobs::Sent,
    /// Prior reviews excluded from the two-pass round count when
    /// `settings.review_shape` enables two-pass review on an open PR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub two_pass_baseline: Option<super::passes::Baseline>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Step {
    /// Ask the reviewer for a look at the head, saying why.
    AskReview(String),
    PostFix(String),
    HandFix(Kind),
    StopJob(String),
    /// Start these deferred checks, once review is ready.
    StartDeferred(Vec<String>),
    /// Cancel the owned run with this dispatch dispatch id.
    CancelDeferred(String),
    /// Ready a proof's inputs, holding no proof slot.
    Prepare,
    Prove,
    PostProof,
    /// Hand the PR to the stuck role, for this reason, with what the flow
    /// saw ([`super::stuck`]).
    Stuck(super::Stuck, String),
    /// Answer each open finding the flow concedes to the judge, and
    /// resolve its thread ([`super::stuck::concede`]).
    Concede,
    /// List the findings a two-pass review doesn't fix in the PR's
    /// follow-up issue, answer each, and resolve its thread
    /// ([`super::followup`]).
    FollowUp,
    /// Ask a judge, for these reasons. Empty when a judge already started on
    /// this head and base is all that holds (the request then carries that
    /// judge's reasons), and in decisions saved before steps carried them.
    Judge(Vec<Trigger>),
    UpdateBranch,
    /// Ask GitHub to bring a stalled stage back this way, once
    /// ([`super::recover`]).
    Recover(super::Recovery),
    Merge,
    JoinTrain,
    LeaveTrain,
    DisableAutoMerge,
    CloseAlreadyLanded,
    /// List the PR for its owner, for this one-way door and no other
    /// reason ([`super::approval::ask`]).
    ListOwner(super::Door),
    Retry {
        kind: Failure,
        at: u64,
    },
    Wait {
        until: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaitOn {
    /// Also what a decision saved waiting on Renovate's own merge loads as:
    /// Renovate merges nothing in a repository conaryd lands.
    #[serde(alias = "Renovate")]
    Steward,
    Hold,
    Sweep,
    Train,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OwnerNotice {
    OpenOverDay,
    /// No review of its head came hours after its push.
    NoReviewer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Next {
    pub stage: Stage,
    #[serde(deserialize_with = "super::persist::step::deserialize")]
    pub step: Step,
    pub description: String,
    /// Earliest explicit wait or owned worker deadline, in Unix seconds.
    #[serde(default)]
    pub wait_until: Option<u64>,
    pub overdue_at: Option<u64>,
    /// Since when every check a wait on CI names has been queued for a
    /// runner, none started: capacity, not a stall, so `overdue_at` is
    /// none meanwhile. Left out otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued: Option<u64>,
    #[serde(default, deserialize_with = "super::persist::proof_plan::deserialize")]
    pub proof: Option<ProofPlan>,
    /// The deadline of the proof this decision starts, or of the head's
    /// running proof, and where it came from ([`super::durations`]). Left
    /// out when there's neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<super::durations::Sized>,
    pub wait_on: Option<WaitOn>,
    pub on_usage: bool,
    /// A digest decision, independent of the one executable intention.
    pub owner_notice: Option<OwnerNotice>,
    /// Every switch in effect that stops this PR, whichever of them decided
    /// its step, and what each one holds ([`super::switches`]). Left out
    /// when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switches: Vec<super::Holding>,
    /// The PR's priority level, which orders its proof slot and train
    /// admission and sizes its stall deadline.
    #[serde(default)]
    pub priority: Level,
    /// Every path that half-worked for this PR, this pass or as the ledger
    /// still holds it for its revision ([`super::degraded`]): what came
    /// through one counts as its check's failure. Left out when there are
    /// none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degraded: Vec<super::Degradation>,
    /// The recovery its stall, overdue, asked GitHub for, and GitHub's
    /// answer in full ([`super::recover`]). Left out when there's none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<super::Recovered>,
    /// The owner request this decision lists or joins, and the door it's
    /// for. Left out when it lists no one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<super::Request>,
}
