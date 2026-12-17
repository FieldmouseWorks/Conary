//! Machine-owned configuration and the shared pass entry, without shell
//! commands. A pass reaches GitHub through what [`Connect`] gives it:
//! conary-github's REST client, in conaryd.
use super::{Queue, Work};
use crate::cache::{self, Cache, Etags, Scope};
use crate::{
    anchor,
    flow::{self, Read as _, persist::Result},
};
use conary_core::{Kept, Policy, log, op::Repo};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// conaryd's events configuration file. A running daemon reads it again at
/// each delivery and pass, so every option but those declared `x-live: false`
/// takes effect at the next one.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Runtime {
    /// The address the webhook listener binds.
    #[schemars(extend(
        "x-spender" = false,
        "x-live" = false,
        "x-needs" = "a restart of conaryd: it binds the address once, as it starts"
    ))]
    pub listen: std::net::SocketAddr,
    /// The file holding the webhook secret's exact bytes.
    #[schemars(extend(
        "x-spender" = false,
        "x-live" = false,
        "x-needs" = "a restart of conaryd: it reads the secret once, as it starts"
    ))]
    pub secret_path: PathBuf,
    /// The repositories whose events start passes, as `OWNER/REPO`.
    #[serde(deserialize_with = "repos", serialize_with = "repo_names")]
    #[schemars(with = "Vec<String>", extend("x-spender" = false))]
    pub repos: Vec<conary_core::op::Repo>,
    /// The directory of the mailbox, the delivery record and the flow's state.
    #[schemars(extend(
        "x-spender" = false,
        "x-live" = false,
        "x-needs" = "a restart of conaryd: it opens its mailbox there once, as it starts"
    ))]
    pub data: PathBuf,
    /// The flow's configuration: one file every listed repository's pass
    /// reads, or an object giving each listed repository its own file, keyed
    /// `OWNER/REPO`. A pass reads its own repository's file and no other.
    #[schemars(extend("x-spender" = false))]
    pub flow_config: FlowConfig,
    /// The classification policy file.
    #[schemars(extend("x-spender" = false))]
    pub policy: PathBuf,
    /// The command that prints a GitHub token, run without a shell. Its
    /// arguments may carry a credential, so its value is never printed.
    #[schemars(extend("x-spender" = false, "x-secret" = true))]
    pub token_command: String,
    /// The repository the ledger is anchored in. `null` only when no
    /// repository's flow needs evidence or the train.
    #[schemars(extend("x-spender" = false))]
    pub anchor_repo: Option<String>,
    /// The installed `cn` that runs the flow's plugin jobs.
    #[schemars(extend("x-spender" = false))]
    pub worker: PathBuf,
    /// The GitHub API root.
    #[serde(default = "api")]
    #[schemars(extend("x-spender" = false))]
    pub api: String,
}
/// Which flow configuration file each repository's pass reads.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum FlowConfig {
    /// One file, read by every listed repository's pass.
    One(PathBuf),
    /// Each listed repository's own file, keyed `OWNER/REPO`.
    Each(BTreeMap<String, PathBuf>),
}
impl FlowConfig {
    /// The file `repo`'s pass reads.
    pub fn of(&self, repo: &Repo) -> Result<&Path> {
        match self {
            Self::One(path) => Ok(path),
            Self::Each(files) => files
                .iter()
                .find(|(key, _)| key.parse::<Repo>().is_ok_and(|key| key == *repo))
                .map(|(_, path)| path.as_path())
                .ok_or_else(|| format!("flow_config gives {repo} no file").into()),
        }
    }
}
impl flow::schema::Consistent for Runtime {
    /// Each listed repository has its flow configuration, and only they do:
    /// a key that isn't one, names a repository not listed, or names one
    /// twice is refused with the file, so no pass reads another's. Only a
    /// listed repository is named in the refusal.
    fn consistent(&self) -> Result<()> {
        let FlowConfig::Each(files) = &self.flow_config else {
            return Ok(());
        };
        let mut named: Vec<Repo> = Vec::new();
        for key in files.keys() {
            let repo = key
                .parse::<Repo>()
                .map_err(|_| "flow_config has a key that isn't OWNER/REPO")?;
            // Checked first, so no repository but a listed one is named.
            if !self.repos.contains(&repo) {
                return Err("flow_config names a repository repos doesn't list".into());
            }
            if named.contains(&repo) {
                return Err(format!("flow_config names {repo} twice").into());
            }
            named.push(repo);
        }
        match self.repos.iter().find(|repo| !named.contains(repo)) {
            Some(repo) => Err(format!("flow_config gives {repo} no file").into()),
            None => Ok(()),
        }
    }
}
fn api() -> String {
    "https://api.github.com".into()
}
pub(crate) fn repos<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Vec<conary_core::op::Repo>, D::Error> {
    Vec::<String>::deserialize(d)?
        .into_iter()
        .map(|s| s.parse().map_err(serde::de::Error::custom))
        .collect()
}
pub(crate) fn repo_names<S: serde::Serializer>(
    repos: &[conary_core::op::Repo],
    s: S,
) -> std::result::Result<S::Ok, S::Error> {
    s.collect_seq(repos.iter().map(ToString::to_string))
}

/// How a pass reaches GitHub: conaryd's is conary-github's REST client
/// (`conary_github::events::Rest`). Each pass and each retirement connects
/// once, and asks nothing more of GitHub once its connection has met a rate
/// limit ([`flow::Read::limited`]). Different repositories' passes connect
/// side by side, so it's shared between threads.
pub trait Connect: Sync {
    /// GitHub, as one pass asks it.
    type GitHub: flow::Write + anchor::Anchors;
    /// GitHub as `runtime` names it, its `api` asked with its
    /// `token_command`'s tokens: its reads asked on condition from `etags`
    /// when there are any, the statuses it posts recorded in `queue`, so
    /// their echoes are told from anyone else's, and every call after the
    /// first rate limit it meets failing with that limit, unasked.
    fn connect(
        &self,
        runtime: &Runtime,
        etags: Option<&Etags>,
        queue: &std::sync::Arc<Queue>,
    ) -> Result<Self::GitHub>;
}

#[derive(Clone, Copy, Default)]
struct RetireFallback<'a> {
    flow_config: Option<&'a Path>,
    anchor_repo: Option<&'a str>,
}

/// The events configuration as a running daemon reads it: again at each
/// delivery and pass, but for the options the schema declares
/// `x-live: false` ([`flow::schema::Live`]).
pub type Live = flow::schema::Live<Runtime>;
impl Live {
    fn retire_fallback(&self, repo: &str) -> RetireFallback<'_> {
        RetireFallback {
            flow_config: repo
                .parse::<Repo>()
                .ok()
                .and_then(|repo| self.started().flow_config.of(&repo).ok()),
            anchor_repo: self.started().anchor_repo.as_deref(),
        }
    }

    /// The repositories listed now, as the receiver takes them.
    pub fn repos(&self) -> Result<Vec<String>> {
        Ok(self.read()?.repos.iter().map(ToString::to_string).collect())
    }
    /// One work item: a pass of its repository, under the configuration as
    /// it reads now, reaching GitHub through `connect`, its reads asked on
    /// condition from `etags` when there's a store. A repository no longer
    /// listed retires its mailbox.
    pub fn work(
        &self,
        connect: &impl Connect,
        ledger: &Kept,
        work: &Work,
        queue: &std::sync::Arc<Queue>,
        etags: Option<&Etags>,
    ) -> Result<Vec<flow::Report>> {
        let runtime = self.read()?;
        if !runtime
            .repos
            .iter()
            .any(|r| r.to_string().eq_ignore_ascii_case(&work.repo))
        {
            return runtime.retire_with_fallback(
                connect,
                ledger,
                work,
                queue,
                etags,
                self.retire_fallback(&work.repo),
            );
        }
        runtime.pass(connect, ledger, work, queue, etags)
    }
}

#[cfg(test)]
impl Live {
    pub(crate) fn retire_with_github<G: flow::Write + anchor::Anchors>(
        &self,
        github: &G,
        ledger: &Kept,
        work: &Work,
    ) -> Result<Vec<flow::Report>> {
        let runtime = self.read()?;
        runtime.retire_with_github_fallback(github, ledger, work, self.retire_fallback(&work.repo))
    }
}

impl Live {
    /// The worker: each repository's pass runs as it comes due, beside the
    /// other repositories' and never beside another of its own. A failed
    /// pass books its repository's recovery and the rest go on. Only
    /// [`Queue::stop`], the mailbox's own errors, or a panic past a pass,
    /// stop it, once the passes running end. Every pass reads GitHub on condition
    /// from the flow's answers in its one cache, opened here, once, in
    /// `cache_dir` or else `cache` in the data directory (which takes effect
    /// only at a restart), and reads the
    /// ledger from one copy kept here for all of them ([`Kept`]). The log names
    /// the repository and its retry, never an error's text, which no
    /// webhook reaches but a token command's output might. Every pass
    /// reaches GitHub through `connect`.
    pub fn run(
        &self,
        connect: &impl Connect,
        ledger: &Path,
        cache_dir: Option<&Path>,
        queue: &std::sync::Arc<Queue>,
    ) -> Result<()> {
        queue.set_events_config(self.path())?;
        self.started().restart(queue)?;
        // One copy of the ledger for every repository's passes, each read on
        // from where the last left it (FieldmouseWorks/Conary#699).
        let ledger = Kept::new(ledger);
        let ledger = &ledger;
        // A cache that can't be opened isn't used: every pass asks in
        // full, and the worker runs all the same.
        let etags = cache::kept(Cache::open_for(cache_dir, &self.started().data), "conaryd")
            .map(|c| c.etags(Scope::Flow));
        queue.work(
            |work| self.work(connect, ledger, work, queue, etags.as_ref()),
            |repo, recovery| {
                eprintln!(
                    "conaryd: a flow pass of {repo} failed ({} in a row); it runs again at {}, its kicks and bookings kept",
                    recovery.attempts, recovery.at
                );
                if let Ok(Some(until)) = queue.limited(flow::jobs::now()) {
                    eprintln!(
                        "conaryd: GitHub's rate limit holds every repository's passes until {until}"
                    );
                }
            },
        )
    }
}
impl Runtime {
    /// This is the same Pass::run used by cn flow kick. Never accept a path,
    /// executable or policy from a webhook payload. It reaches GitHub
    /// through `connect`, its reads asked on condition from `etags`, the
    /// flow's answers, their cache kept to its limits first, when there are
    /// any, and in full when there aren't. A pass whose connection met a
    /// rate limit fails with it, whatever else failed after, so the mailbox
    /// holds every repository until the time GitHub gave.
    pub fn pass(
        &self,
        connect: &impl Connect,
        ledger: &Kept,
        work: &Work,
        queue: &std::sync::Arc<Queue>,
        etags: Option<&Etags>,
    ) -> Result<Vec<flow::Report>> {
        if let Some(etags) = etags {
            etags.cache().upkeep();
        }
        let github = connect.connect(self, etags, queue)?;
        let reports = self.pass_with(&github, ledger, work, queue);
        match github.limited() {
            Some(limit) => {
                // Its typed cause and wait, never what GitHub said.
                let cause = limit.cause().map(ToString::to_string).unwrap_or_default();
                let asked = limit
                    .retry_after()
                    .map(|s| format!(", GitHub asking to be left alone {s}s"))
                    .unwrap_or_default();
                eprintln!(
                    "conaryd: a flow pass of {} met GitHub's rate limit ({cause}{asked}) and stopped there",
                    work.repo
                );
                Err(limit.into())
            }
            None => reports,
        }
    }
    #[cfg(test)]
    pub(crate) fn pass_with_github<G: flow::Write + anchor::Anchors>(
        &self,
        github: &G,
        ledger: &Kept,
        work: &Work,
        queue: &std::sync::Arc<Queue>,
    ) -> Result<Vec<flow::Report>> {
        self.pass_with(github, ledger, work, queue)
    }

    fn pass_with<G: flow::Write + anchor::Anchors>(
        &self,
        github: &G,
        ledger: &Kept,
        work: &Work,
        queue: &std::sync::Arc<Queue>,
    ) -> Result<Vec<flow::Report>> {
        let repo = self
            .repos
            .iter()
            .find(|r| r.to_string().eq_ignore_ascii_case(&work.repo))
            .ok_or("unlisted repository")?;
        let config = flow::Config::load(self.flow_config.of(repo)?)?;
        let policy = Policy::load(&self.policy)?;
        let needs_ledger =
            config.settings.train || config.evidence.is_some() || self.anchor_repo.is_some();
        let anchor_repo = if needs_ledger {
            let anchor_repo = self
                .anchor_repo
                .as_deref()
                .ok_or("flow evidence and train operations require anchor_repo")?;
            flow::retire::remember_anchor(&self.data, repo, anchor_repo)?;
            Some(anchor_repo)
        } else {
            None
        };
        // Read against a lock-free `Kept` snapshot; open_anchored runs on
        // demand only around critical sections that actually mutate the ledger.
        let public = log::load_public_key(&log::public_path(&log::key_path(ledger.dir())))?;
        drop(ledger.read(&public)?);
        let process = self.launcher(&work.repo, queue);
        let pass = flow::Pass {
            config: &config,
            policy: &policy,
            root: &self.data,
            launcher: &process,
            now: flow::jobs::now(),
            dry_run: false,
            ledger: None,
        };
        let mut with_store = |write: &mut dyn FnMut(&mut conary_core::Store)| -> Result<()> {
            let anchor_repo =
                anchor_repo.ok_or("flow evidence and train operations require anchor_repo")?;
            with_anchored(ledger, github, anchor_repo, write)
        };
        let reports = pass.run_anchored(
            github,
            repo,
            None,
            ledger,
            &public,
            anchor_repo.is_some().then_some(
                &mut with_store
                    as &mut dyn FnMut(&mut dyn FnMut(&mut conary_core::Store)) -> Result<()>,
            ),
        );
        // Ops a limited or failed publish left ahead of the anchor, this
        // pass's or an earlier one's, are published whatever the pass met:
        // checked lock-free, so a pass in step with the anchor never takes
        // the writer lock. The pass's own error comes first.
        let flushed = match anchor_repo {
            Some(anchor_repo) => flush_unpublished(ledger, github, anchor_repo, &public),
            None => Ok(()),
        };
        let reports = reports.and_then(|reports| flushed.map(|()| reports));
        if let Ok(reports) = &reports {
            for report in reports {
                if let Some(next) = &report.next {
                    for d in &next.degraded {
                        eprintln!("conaryd: {repo}#{}: degraded: {d}", report.pr);
                    }
                }
            }
        }
        reports
    }
    /// Drain local and remote vacating work for a repository removed from
    /// live configuration instead of dropping pending work silently,
    /// reaching GitHub through `connect` when the remote work needs it.
    pub fn retire(
        &self,
        connect: &impl Connect,
        ledger: &Kept,
        work: &Work,
        queue: &std::sync::Arc<Queue>,
        etags: Option<&Etags>,
    ) -> Result<Vec<flow::Report>> {
        self.retire_with_fallback(
            connect,
            ledger,
            work,
            queue,
            etags,
            RetireFallback::default(),
        )
    }

    fn retire_with_fallback(
        &self,
        connect: &impl Connect,
        ledger: &Kept,
        work: &Work,
        queue: &std::sync::Arc<Queue>,
        etags: Option<&Etags>,
        fallback: RetireFallback<'_>,
    ) -> Result<Vec<flow::Report>> {
        let now = flow::jobs::now();
        let Ok(repo) = work.repo.parse::<Repo>() else {
            return Ok(vec![]);
        };
        // Ops a limited or failed publish left ahead of the anchor (an
        // earlier retirement's, say) are published by the next retirement,
        // even one with nothing else left to drain.
        if !flow::pause::vacating(&self.data, &repo, now)
            && !self.retire_has_unpublished(ledger, &repo, fallback)?
        {
            return Ok(vec![]);
        }
        let local = flow::retire::local(&self.data, &repo)?;
        if !local.needs_remote && !self.retire_has_unpublished(ledger, &repo, fallback)? {
            return Ok(flow::retire::local_reports(&repo, &local.errors));
        }
        if let Some(etags) = etags {
            etags.cache().upkeep();
        }
        let github = connect.connect(self, etags, queue)?;
        self.retire_remote(&github, ledger, &repo, &local, now, fallback)
    }

    #[cfg(test)]
    pub(crate) fn retire_with_github<G: flow::Write + anchor::Anchors>(
        &self,
        github: &G,
        ledger: &Kept,
        work: &Work,
    ) -> Result<Vec<flow::Report>> {
        self.retire_with_github_fallback(github, ledger, work, RetireFallback::default())
    }

    #[cfg(test)]
    fn retire_with_github_fallback<G: flow::Write + anchor::Anchors>(
        &self,
        github: &G,
        ledger: &Kept,
        work: &Work,
        fallback: RetireFallback<'_>,
    ) -> Result<Vec<flow::Report>> {
        let now = flow::jobs::now();
        let Ok(repo) = work.repo.parse::<Repo>() else {
            return Ok(vec![]);
        };
        // Ops a limited or failed publish left ahead of the anchor (an
        // earlier retirement's, say) are published by the next retirement,
        // even one with nothing else left to drain.
        if !flow::pause::vacating(&self.data, &repo, now)
            && !self.retire_has_unpublished(ledger, &repo, fallback)?
        {
            return Ok(vec![]);
        }
        let local = flow::retire::local(&self.data, &repo)?;
        if !local.needs_remote && !self.retire_has_unpublished(ledger, &repo, fallback)? {
            return Ok(flow::retire::local_reports(&repo, &local.errors));
        }
        self.retire_remote_with(github, ledger, &repo, &local, now, fallback)
    }

    fn retire_fallback_settings(&self, fallback: RetireFallback<'_>) -> Result<flow::Settings> {
        match &self.flow_config {
            FlowConfig::One(path) => Ok(flow::Config::load(path)?.settings),
            FlowConfig::Each(_) => match fallback.flow_config {
                Some(path) => match std::fs::read(path) {
                    Ok(bytes) => {
                        let config: flow::Config = flow::schema::load(&bytes)?.0;
                        Ok(flow::retire::FlowSettings::from_flow(&config.settings).into_flow())
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        Ok(flow::Settings::default())
                    }
                    Err(e) => Err(e.into()),
                },
                None => Ok(flow::Settings::default()),
            },
        }
    }

    fn retire_plan(
        &self,
        repo: &Repo,
        fallback: RetireFallback<'_>,
    ) -> Result<(flow::Settings, Option<String>)> {
        let saved = flow::retire::remembered(&self.data, repo)?;
        let anchor_repo = self.retire_anchor_repo(saved.as_ref(), fallback);
        let settings = match saved.and_then(|s| s.flow) {
            Some(flow) => {
                let legacy_flow = flow.flow_authors.has_legacy();
                let legacy_review = flow.review_authors.has_legacy();
                let mut settings = flow.into_flow();
                if legacy_flow || legacy_review {
                    let fallback_settings = self.retire_fallback_settings(fallback)?;
                    if legacy_flow {
                        for account in fallback_settings.flow_authors.iter() {
                            settings.flow_authors.insert(account.clone());
                        }
                    }
                    if legacy_review {
                        for account in fallback_settings.review_authors.iter() {
                            settings.review_authors.insert(account.clone());
                        }
                    }
                }
                settings
            }
            None => self.retire_fallback_settings(fallback)?,
        };
        Ok((settings, anchor_repo))
    }

    fn retire_remote_with<G: flow::Write + anchor::Anchors>(
        &self,
        github: &G,
        ledger: &Kept,
        repo: &Repo,
        local: &flow::retire::Local,
        now: u64,
        fallback: RetireFallback<'_>,
    ) -> Result<Vec<flow::Report>> {
        let (settings, anchor_repo) = self.retire_plan(repo, fallback)?;
        let mut with_store = |write: &mut dyn FnMut(&mut conary_core::Store)| -> Result<()> {
            let anchor_repo = anchor_repo
                .as_deref()
                .ok_or("pending landing needs an anchored ledger")?;
            with_anchored(ledger, github, anchor_repo, write)
        };
        let reports = flow::retire::remote(
            &self.data,
            repo,
            &settings,
            github,
            anchor_repo.is_some().then_some(
                &mut with_store
                    as &mut dyn FnMut(&mut dyn FnMut(&mut conary_core::Store)) -> Result<()>,
            ),
            now,
            &local.errors,
        );
        // As at a pass's end: published whatever the drain met, and the
        // drain's own error first.
        let flushed = match anchor_repo.as_deref() {
            Some(anchor_repo) => public_key(ledger).and_then(|public| match public {
                Some(public) => flush_unpublished(ledger, github, anchor_repo, &public),
                None => Ok(()),
            }),
            None => Ok(()),
        };
        reports.and_then(|reports| flushed.map(|()| reports))
    }

    /// Whether a retirement of `repo` has ops ahead of the ledger's anchor
    /// to publish, with nothing else left to drain: skipped without reading
    /// the ledger when no anchor repository is configured or remembered, and
    /// read lock-free without parsing `retire.json` when one already is.
    fn retire_has_unpublished(
        &self,
        ledger: &Kept,
        repo: &Repo,
        fallback: RetireFallback<'_>,
    ) -> Result<bool> {
        let has_anchor_repo = self.anchor_repo.is_some()
            || fallback.anchor_repo.is_some()
            || flow::retire::remembered(&self.data, repo)?.is_some_and(|s| s.anchor_repo.is_some());
        if !has_anchor_repo {
            return Ok(false);
        }
        let Some(public) = public_key(ledger)? else {
            return Ok(false);
        };
        unpublished_anchor(ledger, &public)
    }

    /// The anchor repository a retirement of a repository publishes to:
    /// conaryd's own, the one its live passes remembered, or the fallback.
    fn retire_anchor_repo(
        &self,
        saved: Option<&flow::retire::Remembered>,
        fallback: RetireFallback<'_>,
    ) -> Option<String> {
        self.anchor_repo
            .clone()
            .or_else(|| saved.and_then(|s| s.anchor_repo.clone()))
            .or_else(|| fallback.anchor_repo.map(ToOwned::to_owned))
    }

    /// [`Self::retire_remote_with`], failing with the rate limit `github`
    /// met when it met one.
    fn retire_remote<G: flow::Write + anchor::Anchors>(
        &self,
        github: &G,
        ledger: &Kept,
        repo: &Repo,
        local: &flow::retire::Local,
        now: u64,
        fallback: RetireFallback<'_>,
    ) -> Result<Vec<flow::Report>> {
        let reports = self.retire_remote_with(github, ledger, repo, local, now, fallback);
        match github.limited() {
            Some(limit) => {
                let cause = limit.cause().map(ToString::to_string).unwrap_or_default();
                let asked = limit
                    .retry_after()
                    .map(|s| format!(", GitHub asking to be left alone {s}s"))
                    .unwrap_or_default();
                eprintln!(
                    "conaryd: retiring {repo} met GitHub's rate limit ({cause}{asked}) and stopped there"
                );
                Err(limit.into())
            }
            None => reports,
        }
    }

    /// Launches this repository's workers, and kicks it again as each one
    /// exits, so the next pass reads its answer, its failure or its
    /// cancellation without waiting for GitHub or a deadline.
    pub fn launcher(&self, repo: &str, queue: &std::sync::Arc<Queue>) -> flow::jobs::Process {
        flow::jobs::Process {
            worker: self.worker.clone(),
            ended: Some(ended(repo, queue)),
        }
    }
    /// Kicks every repository once, as the daemon starts, so a worker that
    /// answered while no daemon ran, or before its exit was kicked, is read
    /// by that first pass. Then it watches each worker with no answer yet,
    /// one an earlier daemon launched that may still run, and kicks its
    /// repository as it exits, however it ended, its cancellation by this
    /// daemon included.
    pub fn restart(&self, queue: &std::sync::Arc<Queue>) -> Result<()> {
        for repo in &self.repos {
            queue.kick(super::Kick {
                repo: repo.to_string(),
                pr: None,
            })?;
        }
        for repo in &self.repos {
            let watched =
                flow::jobs::outstanding(&flow::persist::dir(&self.data, repo)).and_then(|jobs| {
                    jobs.iter()
                        .try_for_each(|job| flow::jobs::watch(job, ended(&repo.to_string(), queue)))
                });
            if watched.is_err() {
                eprintln!(
                    "conaryd: the flow workers {repo} had running can't all be watched; their deadlines are still booked"
                );
            }
        }
        Ok(())
    }
}
/// The ledger open for writing, anchored in `anchor_repo`, opened from what
/// `ledger` keeps. What it kept goes back to it when the open fails before
/// using it, on GitHub, so the next pass still reads on from there.
fn open_anchored(
    ledger: &Kept,
    anchors: &dyn anchor::Anchors,
    anchor_repo: &str,
) -> Result<anchor::Anchored> {
    let key = log::load_signing_key(&log::key_path(ledger.dir()))?;
    let mut prepared = ledger.prepare(&key);
    let anchored = anchor::open_from(&mut prepared, ledger.dir(), key, anchors, anchor_repo);
    if let Some(unused) = prepared {
        ledger.give_back(unused);
    }
    Ok(anchored?)
}

/// Whether `ledger` has locally appended ops ahead of the saved anchor,
/// checked lock-free against the [`Kept`] snapshot.
fn unpublished_anchor(ledger: &Kept, public: &ed25519_dalek::VerifyingKey) -> Result<bool> {
    let head = ledger.read(public)?.head();
    Ok(match log::load_anchor(ledger.dir()) {
        Ok(saved) => saved.map(|a| a.op) != head,
        Err(_) => true,
    })
}

/// The ledger's verifying key, `None` when no ledger was set up beside it.
fn public_key(ledger: &Kept) -> Result<Option<ed25519_dalek::VerifyingKey>> {
    let public_path = log::public_path(&log::key_path(ledger.dir()));
    if !public_path.exists() {
        return Ok(None);
    }
    Ok(Some(log::load_public_key(&public_path)?))
}

/// Publishes the ops `ledger` holds ahead of its saved anchor, when there
/// are any and GitHub isn't limiting: checked lock-free first, so a ledger
/// in step with its anchor never takes the writer lock.
fn flush_unpublished<G>(
    ledger: &Kept,
    github: &G,
    anchor_repo: &str,
    public: &ed25519_dalek::VerifyingKey,
) -> Result<()>
where
    G: flow::Read + anchor::Anchors,
{
    if github.limited().is_some() || !unpublished_anchor(ledger, public)? {
        return Ok(());
    }
    with_anchored(ledger, github, anchor_repo, |_| ())
}

/// Runs `write` against an on-demand anchored ledger opened from `ledger`,
/// publishing any newly appended (or previously unpublished) ops before
/// returning the store to `ledger` and releasing it.
fn with_anchored<G, T>(
    ledger: &Kept,
    github: &G,
    anchor_repo: &str,
    write: impl FnOnce(&mut conary_core::Store) -> T,
) -> Result<T>
where
    G: flow::Read + anchor::Anchors,
{
    let mut anchored = open_anchored(ledger, github, anchor_repo)?;
    let before = anchored.store.head();
    let out = write(&mut anchored.store);
    // Once limited, the anchor waits for the next pass's publish, which
    // moves it to the log's head, this pass's ops and all. Skip a redundant
    // publish when nothing was appended and the local anchor already matches.
    let needs_publish = anchored.store.head() != before
        || match log::load_anchor(ledger.dir()) {
            Ok(saved) => saved != anchored.store.head(),
            Err(_) => true,
        };
    let published = if github.limited().is_none() && needs_publish {
        anchored.publish(github)
    } else {
        Ok(())
    };
    // Kept for the next pass, whatever this one met.
    ledger.keep(anchored.store);
    published?;
    Ok(out)
}

/// Kicks `repo` once a worker of it has exited. The kick is the mailbox's,
/// durable once made; a worker's deadline stays booked as the backstop for
/// one whose exit nobody saw. It doesn't hold the mailbox: a worker may
/// outlive the daemon's flow, which closes it as it stops, and the next
/// daemon kicks every repository as it starts ([`Runtime::restart`]).
fn ended(repo: &str, queue: &std::sync::Arc<Queue>) -> flow::jobs::Ended {
    let queue = std::sync::Arc::downgrade(queue);
    let repo = repo.to_owned();
    std::sync::Arc::new(move || {
        let Some(queue) = queue.upgrade() else {
            return;
        };
        let kick = super::Kick {
            repo: repo.clone(),
            pr: None,
        };
        if queue.kick(kick).is_err() {
            eprintln!(
                "conaryd: a flow worker of {repo} ended, but its mailbox can't be written; its deadline is still booked"
            );
        }
    })
}
