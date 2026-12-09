//! Wire contract types, validation, execution provenance and conformance
//! fixtures for Conary executable plugins (`docs/plugins.md`).
mod execution;
mod fixtures;
mod names;
mod validate;

pub use execution::{Choice, Context, Executed, Execution, Negotiated, Provenance, Sessions};
pub use fixtures::{Fixture, REPOSITORY, fixtures};
pub use validate::{
    inside_repository, unique_nonblank, valid_git_oid, valid_identity, valid_sha256_digest,
    valid_task,
};

use names::named;
use serde::{Deserialize, Serialize};

/// The first contract: the landing flow's four kinds, no declared offers.
pub const CONTRACT_V1: &str = "conary-plugin v1";
pub const CONTRACT_V2: &str = "conary-plugin v2";
/// Adds execution choices, context boundaries and actual execution provenance.
pub const CONTRACT_V3: &str = "conary-plugin v3";
/// Adds what the flow's plugins need: the PR on fix and judge, a judge's
/// reasons and context, a proof's commit, fix answers and `prepare`.
pub const CONTRACT_V4: &str = "conary-plugin v4";
/// Carries the negotiated describe identity and offers on every work request.
pub const CONTRACT: &str = "conary-plugin v5";
/// Every contract, oldest first; a contract's version is its position plus one.
pub const CONTRACTS: [&str; 5] = [CONTRACT_V1, CONTRACT_V2, CONTRACT_V3, CONTRACT_V4, CONTRACT];
/// Environment variable naming the marker file a plugin creates while waiting
/// for a machine slot and removes once it runs.
pub const WAITING_ENV: &str = "CONARY_PLUGIN_WAITING";

/// The version number of a contract string, when it is one of [`CONTRACTS`].
pub fn version(contract: &str) -> Option<u8> {
    CONTRACTS
        .iter()
        .position(|c| *c == contract)
        .and_then(|i| u8::try_from(i + 1).ok())
}

/// A contract validation, execution provenance, or runner failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure(pub String);

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Failure {}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Self(e.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub engine: String,
    pub session: Option<String>,
}

named! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    pub enum Kind {
        Review = "review",
        Fix = "fix",
        Judge = "judge",
        Proof = "proof",
        /// A general task (v2 and later).
        Job = "job",
        /// Readies a proof's inputs, outside the proof slots (v4 and later).
        Prepare = "prepare",
    }
}

named! {
    /// Why the flow asks for a judge: a closed vocabulary naming the conditions
    /// of `flow::decide`. A judge request carries a nonempty, unique list.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    pub enum Trigger {
        /// The change is classed R2.
        R2 = "r2",
        /// The head's history names an engine the settings send to a judge, or
        /// can't be read in full.
        AuthorEngine = "author_engine",
        /// No CI reported on the head.
        NoCi = "no_ci",
        /// Someone asked for a judge.
        Asked = "asked",
        /// The review loop ended with findings open: at its round limit, after
        /// the stuck role, or on a disputed finding the flow lets block nothing.
        RoundLimit = "round_limit",
        /// A major dependency update not from the dependency bot.
        MajorDependency = "major_dependency",
        /// The PR was retargeted or its description edited after its head was
        /// pushed: the reviewer's word binds only the commit.
        Changed = "changed",
        /// A judge already started on this head and base stays owed, and the
        /// reasons it was asked for weren't recorded (it predates v4).
        Started = "started",
    }
}

/// Serialized in its own contract: older plugins never see newer fields.
#[derive(Clone, Debug)]
pub struct Request {
    pub contract: String,
    pub execution: Option<Execution>,
    /// v5: the identity and offers from the describe process, not a new read
    /// of the plugin's settings. Required on v5 work, absent on describe.
    pub negotiated: Option<Negotiated>,
    pub task: Task,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Task {
    Describe,
    Review {
        repo: String,
        pr: u64,
        base: String,
        head: String,
        author: Identity,
    },
    // The fields marked v4 are left off the wire for an older contract.
    // They default when decoded, so one type reads every contract's requests.
    Fix {
        repo: String,
        /// v4.
        #[serde(default)]
        pr: u64,
        head: String,
        problems: Vec<Problem>,
    },
    Judge {
        repo: String,
        /// v4.
        #[serde(default)]
        pr: u64,
        head: String,
        against: String,
        author: Identity,
        #[serde(default)]
        reviewers: Vec<Identity>,
        /// v4: why the flow asks.
        #[serde(default)]
        why: Vec<Trigger>,
        /// v4: the flow's digest of the findings and answers judged on.
        #[serde(default)]
        context: String,
    },
    Proof {
        repo: String,
        /// v4: the commit whose tree is `tree`.
        #[serde(default)]
        head: String,
        tree: String,
        checks: Vec<String>,
    },
    /// v4, proof plugins only: ready a proof's inputs. Never a verdict.
    Prepare {
        repo: String,
        head: String,
        tree: String,
        checks: Vec<String>,
    },
    /// v2: run a general task. `model` and `effort`, when set, must be
    /// choices the plugin's `describe` offered.
    Job {
        repo: String,
        workdir: String,
        prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Problem {
    Finding { finding: Finding },
    RedCheck { check: String, text: String },
    Conflict { base: String, text: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub path: String,
    pub line: u64,
    pub severity: Severity,
    pub text: String,
}

impl Finding {
    /// A finding names a file inside the repository by a relative path, a
    /// one-based line and a nonblank explanation.
    pub fn valid(&self) -> bool {
        inside_repository(&self.path) && self.line != 0 && !self.text.trim().is_empty()
    }
}

named! {
    /// A finding's severity, most severe first: `P0 < P3` in its order.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    pub enum Severity {
        P0 = "p0",
        P1 = "p1",
        P2 = "p2",
        P3 = "p3",
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Response {
    pub contract: String,
    pub by: Identity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<Executed>,
    #[serde(flatten)]
    pub answer: Answer,
}

impl Response {
    pub fn provenance(&self) -> Option<Provenance> {
        self.execution.clone().map(|execution| Provenance {
            by: self.by.clone(),
            execution,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Answer {
    Describe {
        versions: Vec<String>,
        /// The legacy kinds only: a v1 runner decodes this list into an enum
        /// without `job`, so a newer kind here would make it reject the whole
        /// response.
        kinds: Vec<Kind>,
        /// v2: kinds beyond v1's (`job`), which only a v2 runner reads.
        #[serde(default)]
        v2_kinds: Vec<Kind>,
        /// v4: kinds beyond v3's (`prepare`). An older runner refuses an
        /// unknown kind in `v2_kinds`, so these have their own list.
        #[serde(default)]
        v4_kinds: Vec<Kind>,
        /// v2: models and their efforts. Empty for a program.
        #[serde(default)]
        models: Vec<Model>,
        /// v2: required when the plugin speaks v2.
        #[serde(default)]
        capabilities: Option<Capabilities>,
        /// v2: usage meters the engine can report.
        #[serde(default)]
        meters: Vec<String>,
    },
    Review {
        findings: Vec<Finding>,
    },
    Fix {
        result: FixResult,
        /// v4, required: one answer for each `finding` problem, in order.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers: Option<Vec<FindingAnswer>>,
    },
    Judge {
        verdict: Judgment,
        why: String,
    },
    Proof {
        results: Vec<CheckResult>,
        /// v4, required: the commit the checks ran on, the request's `head`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<String>,
    },
    /// v4: whether a proof's inputs are ready. Never a verdict.
    Prepare {
        ready: bool,
        /// Whether proving needs one of the scarce proof slots.
        slot: bool,
        why: String,
    },
    Job {
        summary: String,
        next: Next,
    },
}

/// A model an engine offers, with the efforts it accepts and the limits the
/// engine knows. Ids and efforts are nonblank and unique.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub id: String,
    pub efforts: Vec<String>,
    #[serde(default)]
    pub context_tokens: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
}

named! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Sandbox {
        /// The engine runs without one.
        None = "none",
        /// The engine brings its own.
        Brings = "brings",
        /// The deployment must provide one.
        Needs = "needs",
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    pub sandbox: Sandbox,
    pub network: bool,
    /// Devices it needs, such as `kvm`; nonblank and unique.
    pub devices: Vec<String>,
    pub mcp: bool,
}

/// How a job ends, mirroring a job runner's `await`, `ask` and `done`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Next {
    Await {
        url: String,
    },
    Ask {
        question: String,
        default: String,
        one_way: bool,
    },
    Done,
}

impl Next {
    pub fn valid(&self) -> bool {
        let ok = |s: &str| !s.trim().is_empty();
        match self {
            Self::Await { url } => ok(url),
            Self::Ask {
                question, default, ..
            } => ok(question) && ok(default),
            Self::Done => true,
        }
    }
}

/// What a v2 plugin declares. Checked once, at describe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Offers {
    pub models: Vec<Model>,
    pub capabilities: Capabilities,
    pub meters: Vec<String>,
}

impl Offers {
    pub fn valid(&self, kinds: &[Kind]) -> bool {
        unique_nonblank(self.models.iter().map(|m| &*m.id))
            && self
                .models
                .iter()
                .all(|m| unique_nonblank(m.efforts.iter().map(String::as_str)))
            && unique_nonblank(self.capabilities.devices.iter().map(String::as_str))
            && unique_nonblank(self.meters.iter().map(String::as_str))
            // A proof is a program: a model never runs the checks, nor
            // readies their inputs.
            && !(!self.models.is_empty()
                && kinds.iter().any(|k| matches!(k, Kind::Proof | Kind::Prepare)))
    }

    /// Whether work may ask for this model and effort.
    pub fn allows(&self, model: Option<&str>, effort: Option<&str>) -> bool {
        match (model, effort) {
            (None, None) => true,
            (None, Some(_)) => false,
            (Some(m), e) => self
                .models
                .iter()
                .find(|x| x.id == m)
                .is_some_and(|x| e.is_none_or(|e| x.efforts.iter().any(|f| f == e))),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FixResult {
    Pushed {
        head: String,
    },
    Unable {
        why: String,
    },
    /// v4: nothing needed a push. Valid only when no answer says `fixed`.
    Unchanged,
}

/// A fix's answer to one finding it was handed. `problem` is that finding's
/// index in the request's `problems`, so a missing, extra or reordered answer
/// can't pass for another.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindingAnswer {
    pub problem: usize,
    pub fixed: bool,
    pub reply: String,
}

named! {
    /// The one vocabulary of a judge's verdict, on the wire and in the flow's
    /// markers. `Misdescribed` is its own word, not a `Fail` with a reason: the
    /// flow hands a wrong description to a different fix than failing code.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Judgment {
        Pass = "pass",
        Fail = "fail",
        Owner = "owner",
        Misdescribed = "misdescribed",
    }
}

impl Judgment {
    /// Its wire word, the one [`Self::as_str`] gives.
    pub const fn word(self) -> &'static str {
        self.as_str()
    }

    /// Parses a wire word; anything else is `None`, so callers fail closed.
    pub fn from_word(word: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|j| j.as_str() == word)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckResult {
    pub check: String,
    pub verdict: Verdict,
    pub why: String,
}

named! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Verdict {
        Pass = "pass",
        Fail = "fail",
    }
}

impl Answer {
    /// The kind of work this answers; a description answers none.
    pub fn kind(&self) -> Option<Kind> {
        match self {
            Self::Describe { .. } => None,
            Self::Review { .. } => Some(Kind::Review),
            Self::Fix { .. } => Some(Kind::Fix),
            Self::Judge { .. } => Some(Kind::Judge),
            Self::Proof { .. } => Some(Kind::Proof),
            Self::Job { .. } => Some(Kind::Job),
            Self::Prepare { .. } => Some(Kind::Prepare),
        }
    }
}

impl Task {
    pub fn kind(&self) -> Option<Kind> {
        match self {
            Self::Describe => None,
            Self::Review { .. } => Some(Kind::Review),
            Self::Fix { .. } => Some(Kind::Fix),
            Self::Judge { .. } => Some(Kind::Judge),
            Self::Proof { .. } => Some(Kind::Proof),
            Self::Job { .. } => Some(Kind::Job),
            Self::Prepare { .. } => Some(Kind::Prepare),
        }
    }

    /// The fields v4 added to this kind, left off an older contract's wire.
    fn v4_fields(&self) -> &'static [&'static str] {
        match self {
            Self::Fix { .. } => &["pr"],
            Self::Judge { .. } => &["pr", "why", "context"],
            Self::Proof { .. } => &["head"],
            _ => &[],
        }
    }
}

impl<'de> Deserialize<'de> for Request {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            contract: String,
            execution: Option<Execution>,
            negotiated: Option<Negotiated>,
            #[serde(flatten)]
            task: Task,
        }
        let wire = Wire::deserialize(deserializer)?;
        if version(&wire.contract).is_some_and(|v| v >= 5) && wire.task.kind().is_some() {
            let negotiated = wire
                .negotiated
                .as_ref()
                .ok_or_else(|| serde::de::Error::missing_field("negotiated"))?;
            let execution = wire
                .execution
                .as_ref()
                .ok_or_else(|| serde::de::Error::missing_field("execution"))?;
            negotiated
                .validate(execution)
                .map_err(serde::de::Error::custom)?;
        }
        Ok(Self {
            contract: wire.contract,
            execution: wire.execution,
            negotiated: wire.negotiated,
            task: wire.task,
        })
    }
}

impl Serialize for Request {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            contract: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            execution: Option<&'a Execution>,
            #[serde(skip_serializing_if = "Option::is_none")]
            negotiated: Option<&'a Negotiated>,
            #[serde(flatten)]
            task: &'a Task,
        }
        let mut wire = serde_json::to_value(Wire {
            contract: &self.contract,
            execution: self.execution.as_ref(),
            negotiated: (version(&self.contract).is_some_and(|v| v >= 5)
                && self.task.kind().is_some())
            .then_some(self.negotiated.as_ref())
            .flatten(),
            task: &self.task,
        })
        .map_err(serde::ser::Error::custom)?;
        if version(&self.contract).is_none_or(|v| v < 4)
            && let Some(object) = wire.as_object_mut()
        {
            for field in self.task.v4_fields() {
                object.remove(*field);
            }
        }
        wire.serialize(serializer)
    }
}

impl Request {
    /// Negotiation is always sent in the v1 envelope, so any plugin can
    /// answer it and name the versions it speaks.
    pub fn describe() -> Self {
        Self {
            contract: CONTRACT_V1.into(),
            execution: None,
            negotiated: None,
            task: Task::Describe,
        }
    }

    /// Work is sent in the negotiated version.
    pub fn work(contract: &str, task: Task) -> Self {
        Self {
            contract: contract.into(),
            execution: None,
            negotiated: None,
            task,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(path: &str) -> Finding {
        Finding {
            path: path.into(),
            line: 1,
            severity: Severity::P2,
            text: "defect".into(),
        }
    }

    #[test]
    fn findings_stay_inside_the_repository() {
        for path in ["src/lib.rs", "./src/lib.rs", "src/../lib.rs", "a/b/../../c"] {
            assert!(finding(path).valid(), "{path}");
        }
        for path in [
            "",
            " ",
            "/etc/passwd",
            "//etc/passwd",
            "..",
            "../outside.rs",
            "../../outside.rs",
            "src/../../outside.rs",
            "a/b/../../../outside.rs",
            "./../outside.rs",
            ".",
            "src/..",
            "..\\outside.rs",
            "src/\0lib.rs",
        ] {
            assert!(!finding(path).valid(), "{path}");
        }
    }

    #[test]
    fn offers_are_checked_and_proof_is_a_program() {
        let model = |id: &str, efforts: &[&str]| Model {
            id: id.into(),
            efforts: efforts.iter().map(|e| (*e).into()).collect(),
            context_tokens: None,
            max_output_tokens: None,
        };
        let offers = |models| Offers {
            models,
            capabilities: Capabilities {
                sandbox: Sandbox::None,
                network: false,
                devices: vec![],
                mcp: false,
            },
            meters: vec![],
        };
        let o = offers(vec![model("m", &["low", "high"])]);
        assert!(o.valid(&[Kind::Job]));
        assert!(!o.valid(&[Kind::Job, Kind::Proof]));
        assert!(offers(vec![]).valid(&[Kind::Proof]));
        assert!(!offers(vec![model("m", &[]), model("m", &[])]).valid(&[Kind::Job]));
        assert!(!offers(vec![model("m", &["a", "a"])]).valid(&[Kind::Job]));
        assert!(o.allows(Some("m"), Some("low")));
        assert!(o.allows(None, None));
        assert!(!o.allows(Some("m"), Some("max")));
        assert!(!o.allows(Some("x"), None));
        assert!(!o.allows(None, Some("low")));
    }

    #[test]
    fn findings_need_a_line_and_text() {
        assert!(
            !Finding {
                line: 0,
                ..finding("src/lib.rs")
            }
            .valid()
        );
        assert!(
            !Finding {
                text: " ".into(),
                ..finding("src/lib.rs")
            }
            .valid()
        );
    }
}
