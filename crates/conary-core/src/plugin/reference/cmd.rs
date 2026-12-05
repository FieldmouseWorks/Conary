//! Minimal generic CLI wrapper plugin for `review`, `fix`, `judge`, and
//! optionally `job`.
//!
//! Reads configuration from the JSON file named by [`CONFIG_ENV`] or from the
//! per-kind shell command environment variables ([`REVIEW_CMD_ENV`],
//! [`FIX_CMD_ENV`], [`JUDGE_CMD_ENV`], [`JOB_CMD_ENV`]).
//!
//! For real work, writes the incoming `conary-plugin` JSON request to the
//! wrapped command's stdin, removes [`crate::plugin::WAITING_ENV`] from its
//! environment, parses one JSON answer object from its stdout, enforces session
//! independence and `conary-plugin v5` negotiated provenance, and writes the
//! validated [`crate::plugin::Response`] to stdout.
//!
//! Recognizes [`crate::plugin::REPOSITORY`] (`conary-test/plugin-conformance`)
//! without spawning external commands.

use super::super::{
    Answer, Capabilities, Context, Executed, Failure, FindingAnswer, FixResult, Identity, Judgment,
    Kind, Model, Next, Offers, Problem, REPOSITORY, Request, Response, Sandbox, Task, WAITING_ENV,
    valid_identity, version,
};
use super::{
    CaptureMode, MAX_CMD_STDOUT_BYTES, fresh_session, read_request, run_bounded, run_stdio_with,
    supported_versions, write_response,
};
use serde::Deserialize;
use std::io::{Read, Seek, Write};
use std::path::Path;
use std::process::{Command, Stdio};

/// Environment variable naming the JSON configuration file for
/// `conary-cmd-plugin`.
pub const CONFIG_ENV: &str = "CONARY_CMD_PLUGIN_CONFIG";
/// Optional shell command env var for `review` when `CONARY_CMD_PLUGIN_CONFIG`
/// does not define `commands.review`.
pub const REVIEW_CMD_ENV: &str = "CONARY_CMD_REVIEW";
/// Optional shell command env var for `fix` when `CONARY_CMD_PLUGIN_CONFIG`
/// does not define `commands.fix`.
pub const FIX_CMD_ENV: &str = "CONARY_CMD_FIX";
/// Optional shell command env var for `judge` when `CONARY_CMD_PLUGIN_CONFIG`
/// does not define `commands.judge`.
pub const JUDGE_CMD_ENV: &str = "CONARY_CMD_JUDGE";
/// Optional shell command env var for `job` when `CONARY_CMD_PLUGIN_CONFIG`
/// does not define `commands.job`.
pub const JOB_CMD_ENV: &str = "CONARY_CMD_JOB";

const DEFAULT_ENGINE: &str = "conary-cmd";
const DEFAULT_SHELL: &str = "/bin/sh";

/// Configuration for `conary-cmd-plugin`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CmdConfig {
    #[serde(default = "default_engine")]
    pub engine: String,
    #[serde(default)]
    pub models: Vec<Model>,
    #[serde(default = "default_capabilities")]
    pub capabilities: Capabilities,
    #[serde(default)]
    pub meters: Vec<String>,
    #[serde(default)]
    pub commands: CmdCommands,
}

/// Per-kind command specifications (explicit argv arrays `[program, arg...]`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CmdCommands {
    pub review: Option<Vec<String>>,
    pub fix: Option<Vec<String>>,
    pub judge: Option<Vec<String>>,
    pub job: Option<Vec<String>>,
}

fn default_engine() -> String {
    DEFAULT_ENGINE.into()
}

fn default_capabilities() -> Capabilities {
    Capabilities {
        sandbox: Sandbox::Needs,
        network: false,
        devices: vec![],
        mcp: false,
    }
}

impl Default for CmdConfig {
    fn default() -> Self {
        Self {
            engine: default_engine(),
            models: vec![],
            capabilities: default_capabilities(),
            meters: vec![],
            commands: CmdCommands::default(),
        }
    }
}

impl CmdConfig {
    /// Parses and validates a JSON configuration string.
    pub fn parse(raw: &str) -> Result<Self, Failure> {
        let cfg: Self = serde_json::from_str(raw)
            .map_err(|e| Failure(format!("invalid {CONFIG_ENV} JSON: {e}")))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Loads configuration from `CONARY_CMD_PLUGIN_CONFIG` (if set) and
    /// fills any unset kind from `CONARY_CMD_REVIEW` / `CONARY_CMD_FIX` /
    /// `CONARY_CMD_JUDGE` / `CONARY_CMD_JOB`.
    pub fn from_env() -> Result<Self, Failure> {
        let mut cfg = match std::env::var_os(CONFIG_ENV) {
            None => Self::default(),
            Some(path) if path.is_empty() => return Err(Failure(format!("{CONFIG_ENV} is empty"))),
            Some(path) => {
                let raw = std::fs::read_to_string(&path).map_err(|e| {
                    Failure(format!(
                        "failed to read {CONFIG_ENV} ({}): {e}",
                        Path::new(&path).display()
                    ))
                })?;
                Self::parse(&raw)?
            }
        };
        apply_env_command(&mut cfg.commands.review, REVIEW_CMD_ENV)?;
        apply_env_command(&mut cfg.commands.fix, FIX_CMD_ENV)?;
        apply_env_command(&mut cfg.commands.judge, JUDGE_CMD_ENV)?;
        apply_env_command(&mut cfg.commands.job, JOB_CMD_ENV)?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<(), Failure> {
        if self.engine.trim().is_empty() {
            return Err(Failure(
                "command plugin engine name must not be blank".into(),
            ));
        }
        for (name, argv) in [
            ("review", &self.commands.review),
            ("fix", &self.commands.fix),
            ("judge", &self.commands.judge),
            ("job", &self.commands.job),
        ] {
            if let Some(args) = argv
                && args.first().is_none_or(|p| p.trim().is_empty())
            {
                return Err(Failure(format!(
                    "command for '{name}' must have a nonblank executable"
                )));
            }
        }
        let (v1, v2) = self.advertised_kinds();
        let mut all = v1;
        all.extend(v2);
        if !self.offers().valid(&all) {
            return Err(Failure(
                "invalid models, capabilities, or meters in command plugin config".into(),
            ));
        }
        Ok(())
    }

    fn offers(&self) -> Offers {
        Offers {
            models: self.models.clone(),
            capabilities: self.capabilities.clone(),
            meters: self.meters.clone(),
        }
    }

    fn any_command_configured(&self) -> bool {
        self.commands.review.is_some()
            || self.commands.fix.is_some()
            || self.commands.judge.is_some()
            || self.commands.job.is_some()
    }

    /// Returns `(v1_kinds, v2_kinds)` advertised by `describe`. When no
    /// commands are configured at all, advertises `review`, `fix`, and `judge`
    /// so `cn plugin check` validates the reference plugin out of the box.
    fn advertised_kinds(&self) -> (Vec<Kind>, Vec<Kind>) {
        if !self.any_command_configured() {
            return (vec![Kind::Review, Kind::Fix, Kind::Judge], vec![]);
        }
        let mut v1 = Vec::new();
        if self.commands.review.is_some() {
            v1.push(Kind::Review);
        }
        if self.commands.fix.is_some() {
            v1.push(Kind::Fix);
        }
        if self.commands.judge.is_some() {
            v1.push(Kind::Judge);
        }
        let mut v2 = Vec::new();
        if self.commands.job.is_some() {
            v2.push(Kind::Job);
        }
        (v1, v2)
    }

    fn command_for(&self, kind: Kind) -> Option<&[String]> {
        match kind {
            Kind::Review => self.commands.review.as_deref(),
            Kind::Fix => self.commands.fix.as_deref(),
            Kind::Judge => self.commands.judge.as_deref(),
            Kind::Job => self.commands.job.as_deref(),
            Kind::Proof | Kind::Prepare => None,
        }
    }
}

fn apply_env_command(slot: &mut Option<Vec<String>>, env_name: &str) -> Result<(), Failure> {
    if slot.is_some() {
        return Ok(());
    }
    if let Some(raw) = std::env::var_os(env_name) {
        let cmd = raw
            .into_string()
            .map_err(|_| Failure(format!("{env_name} must be valid UTF-8")))?;
        if cmd.trim().is_empty() {
            return Err(Failure(format!("{env_name} must not be blank")));
        }
        *slot = Some(vec![DEFAULT_SHELL.into(), "-c".into(), cmd]);
    }
    Ok(())
}

/// Entrypoint for the `conary-cmd-plugin` executable.
pub fn run_stdio() -> std::process::ExitCode {
    run_stdio_with(|stdin, stdout| {
        let config = CmdConfig::from_env()?;
        handle(stdin, stdout, &config)
    })
}

/// Processes a single `conary-plugin` request using `config`.
pub fn handle(reader: impl Read, writer: impl Write, config: &CmdConfig) -> Result<(), Failure> {
    let request = read_request(reader)?;
    let response = dispatch(&request, config)?;
    write_response(&request, &response, writer)
}

fn dispatch(request: &Request, config: &CmdConfig) -> Result<Response, Failure> {
    let contract = request.contract.clone();
    if matches!(request.task, Task::Describe) {
        let (kinds, v2_kinds) = config.advertised_kinds();
        return Ok(Response {
            contract,
            by: Identity {
                engine: config.engine.clone(),
                session: None,
            },
            execution: None,
            answer: Answer::Describe {
                versions: supported_versions(),
                kinds,
                v2_kinds,
                v4_kinds: vec![],
                models: config.models.clone(),
                capabilities: Some(config.capabilities.clone()),
                meters: config.meters.clone(),
            },
        });
    }

    let kind = request
        .task
        .kind()
        .ok_or_else(|| Failure("expected work task".into()))?;
    if matches!(kind, Kind::Proof | Kind::Prepare) {
        return Err(Failure(format!(
            "conary-cmd-plugin does not handle {kind:?}; use conary-proof-plugin for proofs"
        )));
    }

    let v4 = version(&contract).is_some_and(|v| v >= 4);
    let offers = request
        .negotiated
        .as_ref()
        .map_or_else(|| config.offers(), |n| n.offers.clone());
    let engine = config.engine.clone();

    if task_repo(&request.task) == Some(REPOSITORY) {
        return conformance_response(request, config, &engine, &offers, v4);
    }

    let argv = config.command_for(kind).ok_or_else(|| {
        Failure(format!(
            "conary-cmd-plugin: no command configured for kind '{}'; set {CONFIG_ENV} or {}",
            kind_word(kind),
            kind_env(kind)
        ))
    })?;

    let default_session = default_session_for(request, kind)?;
    let output = run_wrapped_command(argv, request, kind, &default_session)?;
    let parsed = parse_command_output(&output, kind)?;

    let session =
        resolve_work_session(request.execution.as_ref(), parsed.session, default_session)?;
    let by = Identity {
        engine,
        session: Some(session),
    };
    valid_identity(&by)?;
    enforce_independence(request, &by)?;
    check_fix_contract_fields(&request.task, &parsed.answer, v4)?;

    let execution = request
        .execution
        .as_ref()
        .map(|req_exec| resolve_work_executed(req_exec, &offers, parsed.model, parsed.effort))
        .transpose()?;

    Ok(Response {
        contract,
        by,
        execution,
        answer: parsed.answer,
    })
}

fn conformance_response(
    request: &Request,
    _config: &CmdConfig,
    engine: &str,
    offers: &Offers,
    v4: bool,
) -> Result<Response, Failure> {
    let (session, answer) = match &request.task {
        Task::Review { .. } => ("conformance-review", Answer::Review { findings: vec![] }),
        Task::Fix { problems, .. }
            if v4
                && problems
                    .iter()
                    .any(|p| matches!(p, Problem::Finding { .. })) =>
        {
            (
                "conformance-fix",
                Answer::Fix {
                    result: FixResult::Unchanged,
                    answers: Some(conformance_finding_answers(problems)),
                },
            )
        }
        Task::Fix { problems, .. } => (
            "conformance-fix",
            Answer::Fix {
                result: FixResult::Unable {
                    why: "Conformance fixture: no writable repository is supplied".into(),
                },
                answers: v4.then(|| conformance_finding_answers(problems)),
            },
        ),
        Task::Judge { .. } => (
            "conformance-judge",
            Answer::Judge {
                verdict: Judgment::Pass,
                why: "Conformance fixture judgment".into(),
            },
        ),
        Task::Job { .. } => (
            "conformance-job",
            Answer::Job {
                summary: "Conformance fixture job".into(),
                next: Next::Done,
            },
        ),
        other => {
            return Err(Failure(format!(
                "conary-cmd-plugin does not handle task kind {:?}",
                other.kind()
            )));
        }
    };
    let execution = request
        .execution
        .as_ref()
        .map(|req_exec| resolve_conformance_executed(req_exec, offers));
    Ok(Response {
        contract: request.contract.clone(),
        by: Identity {
            engine: engine.to_owned(),
            session: Some(session.into()),
        },
        execution,
        answer,
    })
}

fn conformance_finding_answers(problems: &[Problem]) -> Vec<FindingAnswer> {
    problems
        .iter()
        .enumerate()
        .filter(|(_, p)| matches!(p, Problem::Finding { .. }))
        .map(|(problem, _)| FindingAnswer {
            problem,
            fixed: false,
            reply: "Conformance fixture: answered without modifying code".into(),
        })
        .collect()
}

fn resolve_conformance_executed(requested: &super::super::Execution, offers: &Offers) -> Executed {
    let choice_model = requested.choice.as_ref().and_then(|c| c.model.clone());
    let choice_effort = requested.choice.as_ref().and_then(|c| c.effort.clone());
    let model = if offers.models.is_empty() {
        None
    } else {
        choice_model.or_else(|| offers.models.first().map(|m| m.id.clone()))
    };
    Executed {
        model,
        effort: choice_effort,
        context: requested.context.clone(),
    }
}

fn resolve_work_executed(
    requested: &super::super::Execution,
    offers: &Offers,
    reported_model: Option<String>,
    reported_effort: Option<String>,
) -> Result<Executed, Failure> {
    let choice_model = requested.choice.as_ref().and_then(|c| c.model.clone());
    let choice_effort = requested.choice.as_ref().and_then(|c| c.effort.clone());
    let model = match reported_model {
        Some(m) => Some(m),
        None if offers.models.is_empty() => None,
        None => match choice_model {
            Some(m) => Some(m),
            None => {
                return Err(Failure(
                    "wrapped command must report 'model' when models are offered and the request selects none".into(),
                ));
            }
        },
    };
    let effort = reported_effort.or(choice_effort);
    Ok(Executed {
        model,
        effort,
        context: requested.context.clone(),
    })
}

fn resolve_work_session(
    execution: Option<&super::super::Execution>,
    reported_session: Option<String>,
    default_session: String,
) -> Result<String, Failure> {
    if let Some(Context::Continue { session: requested }) = execution.map(|e| &e.context) {
        return match reported_session {
            None => Ok(requested.clone()),
            Some(returned) if returned == *requested => Ok(returned),
            Some(_) => Err(Failure(
                "wrapped command returned a session that differs from the requested continuation session"
                    .into(),
            )),
        };
    }
    Ok(reported_session.unwrap_or(default_session))
}

fn default_session_for(request: &Request, kind: Kind) -> Result<String, Failure> {
    if let Some(exec) = &request.execution {
        match &exec.context {
            Context::Continue { session } => return Ok(session.clone()),
            Context::Fork { .. } if kind == Kind::Judge => {
                return Err(Failure("judge cannot fork a session".into()));
            }
            Context::Fresh | Context::Fork { .. } => {}
        }
    }
    fresh_session(&format!("cmd-{}", kind_word(kind)))
}

fn enforce_independence(request: &Request, by: &Identity) -> Result<(), Failure> {
    let session = by
        .session
        .as_deref()
        .ok_or_else(|| Failure("plugin work response requires a session".into()))?;
    match &request.task {
        Task::Review { author, .. } => {
            if author.session.as_deref() == Some(session) {
                return Err(Failure(
                    "wrapped review command reused the author's session".into(),
                ));
            }
        }
        Task::Judge {
            author, reviewers, ..
        } => {
            if std::iter::once(author)
                .chain(reviewers)
                .any(|other| other.session.as_deref() == Some(session))
            {
                return Err(Failure(
                    "wrapped judge command reused a writer or reviewer session".into(),
                ));
            }
            if let Some(exec) = &request.execution {
                match &exec.context {
                    Context::Continue { session: own } if own != session => {
                        return Err(Failure(
                            "wrapped judge command changed its continuation session".into(),
                        ));
                    }
                    Context::Fork { .. } => {
                        return Err(Failure("judge cannot fork a session".into()));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn check_fix_contract_fields(task: &Task, answer: &Answer, v4: bool) -> Result<(), Failure> {
    if let (Task::Fix { .. }, Answer::Fix { answers, .. }) = (task, answer) {
        if v4 && answers.is_none() {
            return Err(Failure(
                "wrapped fix command omitted required v4 'answers' field".into(),
            ));
        }
        if !v4 && answers.is_some() {
            return Err(Failure(
                "wrapped fix command included 'answers' on a pre-v4 contract".into(),
            ));
        }
    }
    Ok(())
}

fn run_wrapped_command(
    argv: &[String],
    request: &Request,
    kind: Kind,
    default_session: &str,
) -> Result<Vec<u8>, Failure> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| Failure("empty command argv".into()))?;
    // File-backed stdin avoids EPIPE races when a simple command doesn't read
    // stdin and avoids pipe deadlocks if it writes stdout before reading stdin.
    let mut input = tempfile::tempfile()?;
    serde_json::to_writer(&mut input, request)
        .map_err(|e| Failure(format!("failed to serialize request: {e}")))?;
    input.write_all(b"\n")?;
    input.rewind()?;

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::from(input))
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        // Security: never let a wrapped command spoof the slot-wait marker.
        .env_remove(WAITING_ENV)
        .env("CONARY_PLUGIN_KIND", kind_word(kind))
        .env("CONARY_PLUGIN_CONTRACT", &request.contract)
        .env("CONARY_PLUGIN_SESSION", default_session);
    if let Some(repo) = task_repo(&request.task) {
        cmd.env("CONARY_PLUGIN_REPO", repo);
    }
    match request
        .execution
        .as_ref()
        .and_then(|e| e.choice.as_ref())
        .and_then(|c| c.model.as_deref())
    {
        Some(model) => {
            cmd.env("CONARY_PLUGIN_MODEL", model);
        }
        None => {
            cmd.env_remove("CONARY_PLUGIN_MODEL");
        }
    }
    match request
        .execution
        .as_ref()
        .and_then(|e| e.choice.as_ref())
        .and_then(|c| c.effort.as_deref())
    {
        Some(effort) => {
            cmd.env("CONARY_PLUGIN_EFFORT", effort);
        }
        None => {
            cmd.env_remove("CONARY_PLUGIN_EFFORT");
        }
    }

    let out = run_bounded(
        &mut cmd,
        CaptureMode::Prefix(MAX_CMD_STDOUT_BYTES),
        CaptureMode::Tail(0),
    )
    .map_err(|e| Failure(format!("failed to run command '{program}': {e}")))?;
    if !out.status.success() {
        return Err(Failure(format!(
            "wrapped command '{program}' exited unsuccessfully ({})",
            out.status
        )));
    }
    if out.stdout_truncated {
        return Err(Failure(format!(
            "wrapped command '{program}' stdout exceeded {MAX_CMD_STDOUT_BYTES} bytes"
        )));
    }
    Ok(out.stdout)
}

struct ParsedOutput {
    session: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    answer: Answer,
}

fn parse_command_output(stdout: &[u8], expected_kind: Kind) -> Result<ParsedOutput, Failure> {
    let mut value: serde_json::Value = serde_json::from_slice(stdout)
        .map_err(|e| Failure(format!("wrapped command wrote invalid JSON: {e}")))?;
    let obj = value
        .as_object_mut()
        .ok_or_else(|| Failure("wrapped command stdout must be a JSON object".into()))?;
    let session = take_optional_string(obj, "session")?;
    let model = take_optional_string(obj, "model")?;
    let effort = take_optional_string(obj, "effort")?;
    if !obj.contains_key("kind") {
        obj.insert(
            "kind".into(),
            serde_json::Value::String(kind_word(expected_kind).into()),
        );
    }
    let answer: Answer = serde_json::from_value(value)
        .map_err(|e| Failure(format!("wrapped command JSON is not a valid answer: {e}")))?;
    if answer.kind() != Some(expected_kind) {
        return Err(Failure(format!(
            "wrapped command answered kind {:?}, expected {:?}",
            answer.kind(),
            expected_kind
        )));
    }
    Ok(ParsedOutput {
        session,
        model,
        effort,
        answer,
    })
}

fn take_optional_string(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<String>, Failure> {
    match obj.remove(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(Failure(format!(
            "wrapped command field '{key}' must be a string or null"
        ))),
    }
}

fn task_repo(task: &Task) -> Option<&str> {
    match task {
        Task::Describe => None,
        Task::Review { repo, .. }
        | Task::Fix { repo, .. }
        | Task::Judge { repo, .. }
        | Task::Proof { repo, .. }
        | Task::Prepare { repo, .. }
        | Task::Job { repo, .. } => Some(repo.as_str()),
    }
}

fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Review => "review",
        Kind::Fix => "fix",
        Kind::Judge => "judge",
        Kind::Proof => "proof",
        Kind::Job => "job",
        Kind::Prepare => "prepare",
    }
}

fn kind_env(kind: Kind) -> &'static str {
    match kind {
        Kind::Review => REVIEW_CMD_ENV,
        Kind::Fix => FIX_CMD_ENV,
        Kind::Judge => JUDGE_CMD_ENV,
        Kind::Job => JOB_CMD_ENV,
        Kind::Proof | Kind::Prepare => CONFIG_ENV,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_rejects_unknown_fields_and_empty_argv() {
        assert!(CmdConfig::parse(r#"{"unknown": true}"#).is_err());
        assert!(CmdConfig::parse(r#"{"commands":{"fix":[]}}"#).is_err());
        assert!(CmdConfig::parse(r#"{"commands":{"fix":["  "]}}"#).is_err());
        let ok = CmdConfig::parse(r#"{"commands":{"judge":["/usr/bin/true"]}}"#).unwrap();
        assert_eq!(ok.advertised_kinds(), (vec![Kind::Judge], vec![]));
    }

    #[test]
    fn command_output_accepts_omitted_kind_and_rejects_wrong_kind() {
        let parsed = parse_command_output(
            br#"{"verdict":"pass","why":"looks good","session":"s-1"}"#,
            Kind::Judge,
        )
        .unwrap();
        assert_eq!(parsed.session.as_deref(), Some("s-1"));
        assert!(matches!(
            parsed.answer,
            Answer::Judge {
                verdict: Judgment::Pass,
                ..
            }
        ));
        assert!(parse_command_output(br#"{"kind":"review","findings":[]}"#, Kind::Judge).is_err());
    }

    #[test]
    fn resolve_work_executed_never_invents_model_when_request_selects_none() {
        let offers = Offers {
            models: vec![Model {
                id: "m1".into(),
                efforts: vec![],
                context_tokens: None,
                max_output_tokens: None,
            }],
            capabilities: default_capabilities(),
            meters: vec![],
        };
        let requested = super::super::super::Execution {
            choice: None,
            context: Context::Fresh,
        };
        assert!(resolve_work_executed(&requested, &offers, None, None).is_err());
        let ok = resolve_work_executed(&requested, &offers, Some("m1".into()), None).unwrap();
        assert_eq!(ok.model.as_deref(), Some("m1"));
    }

    #[test]
    fn resolve_work_session_preserves_continuation_and_rejects_mismatch() {
        let cont = super::super::super::Execution {
            choice: None,
            context: Context::Continue {
                session: "cont-42".into(),
            },
        };
        assert_eq!(
            resolve_work_session(Some(&cont), None, "unused".into()).unwrap(),
            "cont-42"
        );
        assert_eq!(
            resolve_work_session(Some(&cont), Some("cont-42".into()), "unused".into()).unwrap(),
            "cont-42"
        );
        assert!(
            resolve_work_session(Some(&cont), Some("other-99".into()), "unused".into()).is_err()
        );

        let fresh = super::super::super::Execution {
            choice: None,
            context: Context::Fresh,
        };
        assert_eq!(
            resolve_work_session(Some(&fresh), Some("custom-1".into()), "def-1".into()).unwrap(),
            "custom-1"
        );
    }
}
