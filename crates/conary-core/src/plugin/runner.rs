use super::*;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub deadline: Duration,
    pub response_bytes: usize,
}

/// Why the runner ended a plugin that ran out its active deadline.
pub const EXCEEDED_DEADLINE: &str = "plugin exceeded deadline";
/// Why the runner ended a plugin whose wait for a machine slot reached its
/// [`WaitWatch::cap`].
pub const EXCEEDED_WAIT: &str = "plugin's wait for a machine slot reached its cap";

/// How a caller signals cancellation while a plugin is running.
pub enum Cancel<'a> {
    /// A marker file whose appearance cancels the plugin.
    Path(&'a Path),
    /// A predicate checked during execution; returning `true` cancels it.
    Check(&'a mut dyn FnMut() -> bool),
}

impl Cancel<'_> {
    fn triggered(&mut self) -> bool {
        match self {
            Self::Path(path) => path.exists(),
            Self::Check(check) => check(),
        }
    }
}

/// Where a plugin reports that it is waiting for a machine slot, and how the
/// caller observes wait transitions and accumulated wait duration.
pub struct WaitWatch<'a> {
    /// Passed to the plugin in [`WAITING_ENV`]. Existing means waiting.
    pub marker: &'a Path,
    /// The most waiting in all that is free: a plugin still waiting when
    /// its wait reaches this is ended ([`EXCEEDED_WAIT`]), so a marker that
    /// is never removed can't outlive the deadline it pauses.
    pub cap: Duration,
    /// Called with `(waiting, total_waited)` when waiting starts or ends, and
    /// once with `(false, total_waited)` when execution finishes if any wait
    /// was observed. Returning `Err` aborts the plugin immediately.
    pub on_change: &'a mut dyn FnMut(bool, Duration) -> Result<(), Failure>,
}

fn bad<T>(why: &str) -> Result<T, Failure> {
    Err(Failure(why.into()))
}

pub struct Plugin {
    path: PathBuf,
    limits: Limits,
    pub identity: Identity,
    kinds: Vec<Kind>,
    contract: &'static str,
    /// The negotiated contract's number, from 1.
    version: u8,
    offers: Option<Offers>,
    sessions: Sessions,
    // Session observations must precede any later call's eligibility check,
    // including while a nonjudge call is running and has not reported its ID.
    calls: std::sync::Mutex<()>,
    stderr: Option<std::fs::File>,
}

impl Plugin {
    /// Bound a negotiated plugin's remaining call time.
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.limits.deadline = deadline;
        self
    }

    pub fn describe(path: &Path, limits: Limits) -> Result<Self, Failure> {
        Self::describe_cancellable(path, limits, None)
    }

    /// Negotiate long-running work under the controller's cancellation marker.
    pub fn describe_cancellable(
        path: &Path,
        limits: Limits,
        cancelled: Option<&Path>,
    ) -> Result<Self, Failure> {
        Self::describe_with_cancel(path, limits, cancelled.map(Cancel::Path))
    }

    /// Negotiate long-running work under a cancellation file or callback.
    pub fn describe_with_cancel(
        path: &Path,
        limits: Limits,
        cancelled: Option<Cancel<'_>>,
    ) -> Result<Self, Failure> {
        Self::describe_with_stderr(path, limits, cancelled, None)
    }

    /// Negotiate long-running work under a cancellation file or callback,
    /// optionally redirecting plugin stderr for both `describe` and subsequent
    /// `call` invocations into `stderr` instead of inheriting the process's.
    pub fn describe_with_stderr(
        path: &Path,
        limits: Limits,
        cancelled: Option<Cancel<'_>>,
        stderr: Option<std::fs::File>,
    ) -> Result<Self, Failure> {
        let response = execute(
            path,
            limits,
            &Request::describe(),
            CONTRACT_V1,
            cancelled,
            None,
            stderr.as_ref(),
        )?;
        valid_identity(&response.by)?;
        let Answer::Describe {
            versions,
            kinds,
            v2_kinds,
            v4_kinds,
            models,
            capabilities,
            meters,
        } = response.answer
        else {
            return bad("expected describe response");
        };
        // The highest contract both sides speak.
        let Some(contract) = CONTRACTS
            .into_iter()
            .rev()
            .find(|c| versions.iter().any(|v| v == c))
        else {
            return bad("invalid advertised versions or kinds");
        };
        let version = super::version(contract).expect("a known contract");
        let mut kinds = kinds;
        if kinds.contains(&Kind::Job) {
            return bad("the job kind belongs in v2_kinds, which a v1 runner doesn't read");
        }
        if kinds.contains(&Kind::Prepare) || v2_kinds.contains(&Kind::Prepare) {
            return bad("the prepare kind belongs in v4_kinds, which an older runner doesn't read");
        }
        if v2_kinds.iter().any(|k| *k != Kind::Job) || v4_kinds.iter().any(|k| *k != Kind::Prepare)
        {
            return bad("invalid advertised versions or kinds");
        }
        if version < 2 && !v2_kinds.is_empty() {
            return bad("the job kind needs conary-plugin v2");
        }
        if version < 4 && !v4_kinds.is_empty() {
            return bad("the prepare kind needs conary-plugin v4");
        }
        kinds.extend(v2_kinds);
        kinds.extend(v4_kinds);
        if kinds.is_empty()
            || kinds
                .iter()
                .enumerate()
                .any(|(i, k)| kinds[..i].contains(k))
        {
            return bad("invalid advertised versions or kinds");
        }
        let offers = if version >= 2 {
            let Some(capabilities) = capabilities else {
                return bad("a v2 plugin must declare its capabilities");
            };
            let offers = Offers {
                models,
                capabilities,
                meters,
            };
            if !offers.valid(&kinds) {
                return bad("invalid declared models, capabilities or meters");
            }
            Some(offers)
        } else {
            None
        };
        if kinds.contains(&Kind::Prepare) && !kinds.contains(&Kind::Proof) {
            return bad("prepare is for proof plugins: it needs the proof kind");
        }
        Ok(Self {
            path: path.into(),
            limits,
            identity: response.by,
            kinds,
            contract,
            version,
            offers,
            sessions: Sessions::default(),
            calls: std::sync::Mutex::new(()),
            stderr,
        })
    }

    /// What the plugin declared, when it speaks v2.
    pub fn offers(&self) -> Option<&Offers> {
        self.offers.as_ref()
    }

    pub fn kinds(&self) -> &[Kind] {
        &self.kinds
    }

    pub fn call(&self, task: Task) -> Result<Response, Failure> {
        self.call_cancellable(task, None)
    }

    /// The controller may cancel long work without changing the v1 wire contract.
    pub fn call_cancellable(
        &self,
        task: Task,
        cancelled: Option<&Path>,
    ) -> Result<Response, Failure> {
        self.call_with(task, None, Context::Fresh, cancelled)
    }

    /// Every initial judge starts fresh. Only this handle's own validated
    /// judgment for the same task can be continued; forks are always refused.
    pub fn call_with(
        &self,
        task: Task,
        choice: Option<Choice>,
        context: Context,
        cancelled: Option<&Path>,
    ) -> Result<Response, Failure> {
        self.call_watched(task, choice, context, cancelled, None)
    }

    /// Like [`Self::call_with`], with an optional [`WaitWatch`] so time the
    /// plugin reports spending queued for a machine slot is excluded from its
    /// deadline.
    pub fn call_watched(
        &self,
        task: Task,
        choice: Option<Choice>,
        context: Context,
        cancelled: Option<&Path>,
        wait: Option<&mut WaitWatch<'_>>,
    ) -> Result<Response, Failure> {
        self.call_with_cancel(task, choice, context, cancelled.map(Cancel::Path), wait)
    }

    /// Like [`Self::call_watched`], accepting a cancellation file or callback.
    pub fn call_with_cancel(
        &self,
        task: Task,
        choice: Option<Choice>,
        context: Context,
        cancelled: Option<Cancel<'_>>,
        wait: Option<&mut WaitWatch<'_>>,
    ) -> Result<Response, Failure> {
        let _call = self
            .calls
            .lock()
            .map_err(|_| Failure("plugin call history poisoned".into()))?;
        let Some(kind) = task.kind() else {
            return bad("use describe to negotiate");
        };
        valid_task(&task)?;
        if !self.kinds.contains(&kind) {
            return bad("request kind was not described");
        }
        let configured_choice = choice.is_some();
        let choice = if let Task::Job { model, effort, .. } = &task {
            if choice.as_ref().is_some_and(|c| {
                model.as_ref().is_some_and(|m| c.model.as_ref() != Some(m))
                    || effort
                        .as_ref()
                        .is_some_and(|e| c.effort.as_ref() != Some(e))
            }) {
                return bad("job and execution choices disagree");
            }
            choice.or_else(|| {
                (model.is_some() || effort.is_some()).then(|| Choice {
                    engine: self.identity.engine.clone(),
                    model: model.clone(),
                    effort: effort.clone(),
                })
            })
        } else {
            choice
        };
        let mut request = Request::work(self.contract, task.clone());
        let negotiated = self.offers.as_ref().map(|offers| Negotiated {
            by: self.identity.clone(),
            offers: offers.clone(),
        });
        if self.version >= 5 {
            request.negotiated = negotiated.clone();
        }
        if self.version >= 3 {
            let execution = Execution { choice, context };
            negotiated
                .as_ref()
                .expect("v3 offers")
                .validate(&execution)?;
            request.execution = Some(execution);
        } else if configured_choice || context != Context::Fresh || kind == Kind::Judge {
            return bad("execution choices and independent judges need conary-plugin v3");
        }
        if let Task::Job {
            repo,
            workdir,
            prompt,
            model,
            effort,
        } = &task
        {
            let Some(offers) = &self.offers else {
                return bad("the job kind needs conary-plugin v2");
            };
            if repo.trim().is_empty()
                || workdir.trim().is_empty()
                || workdir.contains('\0')
                || prompt.trim().is_empty()
            {
                return bad("a job needs a repo, workdir and prompt");
            }
            if !offers.allows(model.as_deref(), effort.as_deref()) {
                return bad("job asks for a model or effort the plugin did not offer");
            }
        }
        if let Task::Fix { problems, .. } = &task {
            for problem in problems {
                match problem {
                    Problem::Finding { finding } if !finding.valid() => {
                        return bad("invalid finding");
                    }
                    _ => {}
                }
            }
        }
        if let Some(execution) = &request.execution {
            self.sessions.prepare(&task, &execution.context)?;
        }
        let response = match execute(
            &self.path,
            self.limits,
            &request,
            self.contract,
            cancelled,
            wait,
            self.stderr.as_ref(),
        ) {
            Ok(response) => {
                if request.execution.is_some() {
                    self.sessions.observe(&task, &response)?;
                }
                response
            }
            Err(error) => {
                if request.execution.is_some() {
                    self.sessions.failed(&task)?;
                }
                return Err(error);
            }
        };
        valid_identity(&response.by)?;
        if response.by.engine != self.identity.engine {
            return bad("plugin changed its engine identity");
        }
        if let Some(execution) = &request.execution {
            let Some(actual) = &response.execution else {
                return bad("plugin did not report actual execution");
            };
            negotiated.as_ref().expect("v3 offers").verify(
                execution,
                &Provenance {
                    by: response.by.clone(),
                    execution: actual.clone(),
                },
            )?;
        }
        if let Task::Review { author, .. } | Task::Judge { author, .. } = &task {
            valid_identity(author)?;
            // A session remains its author even if it switches engines.
            // Unknown sessions cannot establish independence within an engine.
            if (author.session.is_some() && author.session == response.by.session)
                || (kind == Kind::Review
                    && author.engine == response.by.engine
                    && (author.session.is_none() || response.by.session.is_none()))
            {
                return bad("the head's author cannot grade it");
            }
        }
        match (&task, &response.answer) {
            (Task::Review { .. }, Answer::Review { findings }) => {
                if !findings.iter().all(Finding::valid) {
                    return bad("invalid finding");
                }
            }
            (Task::Fix { problems, .. }, Answer::Fix { result, answers }) => {
                match result {
                    FixResult::Pushed { head } if !valid_git_oid(head) => {
                        return bad("invalid pushed head");
                    }
                    FixResult::Unable { why } if why.trim().is_empty() => {
                        return bad("missing inability reason");
                    }
                    FixResult::Unchanged if self.version < 4 => {
                        return bad("an unchanged fix needs conary-plugin v4");
                    }
                    _ => {}
                }
                self.valid_answers(problems, result, answers.as_deref())?;
            }
            (Task::Judge { .. }, Answer::Judge { why, .. }) if !why.trim().is_empty() => {}
            (Task::Job { .. }, Answer::Job { summary, next })
                if !summary.trim().is_empty() && next.valid() => {}
            // v4 names exactly the requested head; older contracts name none.
            (Task::Proof { head, .. }, Answer::Proof { head: answered, .. })
                if answered.as_ref() != (self.version >= 4).then_some(head) =>
            {
                return bad(if self.version >= 4 {
                    "a v4 proof answer must name the head it ran on"
                } else {
                    "a proof answer names its head only in conary-plugin v4"
                });
            }
            (Task::Prepare { .. }, Answer::Prepare { why, .. }) if !why.trim().is_empty() => {}
            (Task::Proof { checks, .. }, Answer::Proof { results, .. }) => {
                if checks.len() != results.len()
                    || checks
                        .iter()
                        .enumerate()
                        .any(|(i, c)| checks[..i].contains(c))
                    || checks.iter().any(|c| {
                        results
                            .iter()
                            .filter(|r| &r.check == c && !r.why.trim().is_empty())
                            .count()
                            != 1
                    })
                {
                    return bad("proof must answer each check exactly once with a reason");
                }
            }
            _ => return bad("response kind does not match request or required reason is empty"),
        }
        if let Some(execution) = &request.execution {
            self.sessions
                .accept(&task, &execution.context, &response.by)?;
        }
        Ok(response)
    }

    /// A v4 fix answers each finding it was handed, once and in order; an
    /// older one carries no answers. A fix it claims needs a pushed head.
    fn valid_answers(
        &self,
        problems: &[Problem],
        result: &FixResult,
        answers: Option<&[FindingAnswer]>,
    ) -> Result<(), Failure> {
        let Some(answers) = answers else {
            if self.version >= 4 {
                return bad("a v4 fix must answer each finding");
            }
            return Ok(());
        };
        if self.version < 4 {
            return bad("fix answers need conary-plugin v4");
        }
        let findings = problems
            .iter()
            .enumerate()
            .filter(|(_, p)| matches!(p, Problem::Finding { .. }))
            .map(|(i, _)| i);
        if !findings.eq(answers.iter().map(|a| a.problem))
            || answers.iter().any(|a| a.reply.trim().is_empty())
        {
            return bad("a fix must answer each finding once, in order, with a reply");
        }
        if answers.iter().any(|a| a.fixed) && !matches!(result, FixResult::Pushed { .. }) {
            return bad("a fixed answer needs a pushed head");
        }
        Ok(())
    }

    /// Exercise every advertised kind, including its fixture semantics.
    pub fn check(&self) -> Result<Vec<Kind>, Failure> {
        let mut checked = Vec::new();
        let mut sessions = self.sessions.independent()?;
        for fixture in fixtures() {
            let kind = fixture.task.kind().expect("fixture has a kind");
            let since = super::version(fixture.contract).expect("a known contract");
            if !self.kinds.contains(&kind) || self.version < since {
                continue;
            }
            // Fixtures are separate work contexts. A valid nonjudge result
            // without a session must not retire the next fixture's handle;
            // known IDs still exclude a plugin that reuses them for judging.
            let handle = Self {
                path: self.path.clone(),
                limits: self.limits,
                identity: self.identity.clone(),
                kinds: self.kinds.clone(),
                contract: self.contract,
                version: self.version,
                offers: self.offers.clone(),
                sessions,
                calls: std::sync::Mutex::new(()),
                stderr: self.stderr.as_ref().map(|f| f.try_clone()).transpose()?,
            };
            let response = handle.call(fixture.task.clone())?;
            sessions = handle.sessions.independent()?;
            if !fixture.conforms(&response.answer) {
                return bad("answer does not satisfy conformance fixture");
            }
            if !checked.contains(&kind) {
                checked.push(kind);
            }
        }
        Ok(checked)
    }
}

#[cfg(target_os = "linux")]
struct MarkerWatcher {
    fd: rustix::fd::OwnedFd,
    name: std::ffi::OsString,
}

#[cfg(target_os = "linux")]
impl MarkerWatcher {
    fn new(marker: &Path) -> Option<Self> {
        use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
        let parent = match marker.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let name = marker.file_name()?.to_os_string();
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).ok()?;
        inotify::add_watch(
            &fd,
            parent,
            WatchFlags::CREATE | WatchFlags::MOVED_TO | WatchFlags::DELETE | WatchFlags::MOVED_FROM,
        )
        .ok()?;
        Some(Self { fd, name })
    }

    fn wait(&self, timeout: Duration) {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        use rustix::fs::inotify::{self, ReadFlags};
        use rustix::io::Errno;
        use std::mem::MaybeUninit;
        use std::os::unix::ffi::OsStrExt;

        let until = Instant::now() + timeout;
        let target = self.name.as_bytes();
        let mut buf = [MaybeUninit::<u8>::uninit(); 4096];
        loop {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            let ts = Timespec::try_from(remaining).ok();
            let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
            match poll(&mut fds, ts.as_ref()) {
                Ok(0) => return,
                Ok(_) => {
                    let mut matched = false;
                    let mut reader = inotify::Reader::new(&self.fd, &mut buf);
                    loop {
                        match reader.next() {
                            Err(Errno::WOULDBLOCK) => break,
                            Err(Errno::INTR) => continue,
                            Err(_) => return,
                            Ok(ev) => {
                                if ev.events().contains(ReadFlags::QUEUE_OVERFLOW)
                                    || ev.file_name().map(|n| n.to_bytes()) == Some(target)
                                {
                                    matched = true;
                                }
                            }
                        }
                    }
                    if matched {
                        return;
                    }
                }
                Err(Errno::INTR) => continue,
                Err(_) => {
                    std::thread::sleep(remaining);
                    return;
                }
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
struct MarkerWatcher;

#[cfg(not(target_os = "linux"))]
impl MarkerWatcher {
    fn new(_marker: &Path) -> Option<Self> {
        None
    }

    fn wait(&self, timeout: Duration) {
        std::thread::sleep(timeout);
    }
}

fn execute(
    path: &Path,
    limits: Limits,
    request: &Request,
    contract: &str,
    mut cancelled: Option<Cancel<'_>>,
    mut wait: Option<&mut WaitWatch<'_>>,
    stderr: Option<&std::fs::File>,
) -> Result<Response, Failure> {
    // File-backed stdio avoids deadlocks from a child that never reads stdin,
    // fills stdout before reading, or exits leaving a descendant holding a pipe.
    let mut input = tempfile::tempfile()?;
    serde_json::to_writer(&mut input, request).map_err(|e| Failure(e.to_string()))?;
    input.write_all(b"\n")?;
    input.rewind()?;
    let mut output = tempfile::tempfile()?;
    let stderr_io = match stderr {
        Some(file) => Stdio::from(file.try_clone()?),
        None => Stdio::inherit(),
    };
    let mut command = Command::new(path);
    command
        .stdin(input)
        .stdout(output.try_clone()?)
        .stderr(stderr_io);
    let marker_watch = if let Some(w) = wait.as_deref() {
        let _ = std::fs::remove_file(w.marker);
        command.env(WAITING_ENV, w.marker);
        MarkerWatcher::new(w.marker)
    } else {
        command.env_remove(WAITING_ENV);
        None
    };
    const INITIAL_POLL: Duration = Duration::from_millis(2);
    const MAX_POLL: Duration = Duration::from_millis(250);

    let mut last = Instant::now();
    let mut active = Duration::ZERO;
    let mut waited = Duration::ZERO;
    let mut waiting = false;
    let mut poll = INITIAL_POLL;
    // Its own process group, so that ending it ends whatever it started too.
    let mut child = crate::group::spawn(&mut command)?;
    let status = loop {
        let now = Instant::now();
        let step = now.saturating_duration_since(last);
        last = now;
        let marker_meta = wait
            .as_deref()
            .and_then(|w| std::fs::metadata(w.marker).ok());
        let now_waiting = marker_meta.is_some();
        match (waiting, now_waiting) {
            (false, true) => {
                // Attribute the portion of `step` since the marker was created
                // to `waited`, so a delayed poll wakeup neither drops wait time
                // nor falsely triggers the active deadline.
                let waited_in_step = marker_meta
                    .and_then(|m| m.modified().ok())
                    .and_then(|mt| std::time::SystemTime::now().duration_since(mt).ok())
                    .unwrap_or(Duration::ZERO)
                    .min(step);
                active = active.saturating_add(step.saturating_sub(waited_in_step));
                waited = waited.saturating_add(waited_in_step);
            }
            (true, _) => {
                waited = waited.saturating_add(step);
            }
            (false, false) => {
                active = active.saturating_add(step);
            }
        }
        let result = (|| {
            if cancelled.as_mut().is_some_and(Cancel::triggered) {
                return bad("plugin cancelled");
            }
            if active >= limits.deadline {
                return bad(EXCEEDED_DEADLINE);
            }
            if let Some(w) = wait.as_deref_mut() {
                if now_waiting != waiting {
                    waiting = now_waiting;
                    poll = INITIAL_POLL;
                    (w.on_change)(waiting, waited)?;
                }
                if waiting && waited >= w.cap {
                    return bad(EXCEEDED_WAIT);
                }
            }
            if output.metadata()?.len() > limits.response_bytes as u64 {
                return bad("plugin response too large");
            }
            Ok(child.try_wait()?)
        })();
        match result {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let (remaining, budget) = if waiting {
                    let cap = wait.as_deref().map_or(MAX_POLL, |w| w.cap);
                    (cap.saturating_sub(waited), cap)
                } else {
                    (limits.deadline.saturating_sub(active), limits.deadline)
                };
                // Keep backoff small relative to the active budget so short
                // deadlines and wait-marker transitions aren't overshot by a
                // single sleep, while long-running plugins settle at MAX_POLL.
                let ceiling = MAX_POLL.min((budget / 8).max(INITIAL_POLL));
                let sleep = poll.min(ceiling).min(remaining);
                if !sleep.is_zero() {
                    match &marker_watch {
                        Some(watcher) => watcher.wait(sleep),
                        None => std::thread::sleep(sleep),
                    }
                }
                poll = poll.saturating_mul(2).min(ceiling);
            }
            Err(e) => {
                crate::group::kill(&mut child);
                if let Some(w) = wait.as_deref_mut() {
                    let _ = std::fs::remove_file(w.marker);
                    if waiting || !waited.is_zero() {
                        let _ = (w.on_change)(false, waited);
                    }
                }
                return Err(e);
            }
        }
    };
    if let Some(w) = wait {
        let _ = std::fs::remove_file(w.marker);
        if waiting || !waited.is_zero() {
            (w.on_change)(false, waited)?;
        }
    }
    if !status.success() {
        return bad("plugin exited unsuccessfully");
    }
    output.rewind()?;
    let mut bytes = Vec::new();
    output
        .take((limits.response_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > limits.response_bytes {
        return bad("plugin response too large");
    }
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| Failure(format!("invalid plugin JSON: {e}")))?;
    // A prepare answer is never a verdict: it carries nothing but readiness.
    if matches!(request.task, Task::Prepare { .. })
        && value.as_object().is_some_and(|o| {
            o.keys().any(|k| {
                ![
                    "contract",
                    "by",
                    "execution",
                    "kind",
                    "ready",
                    "slot",
                    "why",
                ]
                .contains(&k.as_str())
            })
        })
    {
        return bad("a prepare answer is never a verdict: it carries only ready, slot and why");
    }
    let response: Response =
        serde_json::from_value(value).map_err(|e| Failure(format!("invalid plugin JSON: {e}")))?;
    if response.contract != contract {
        return bad("wrong plugin contract version");
    }
    Ok(response)
}
