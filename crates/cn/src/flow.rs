use conary_core::op::Repo;
use conary_core::{Policy, log};
use conary_github::cache::{self, Cache};
use conary_github::events::Runtime;
use conary_github::flow::{Config, Pass, Pause, Scope, jobs, pause, schema};
use conary_github::{Api, Tokens, anchor};
use std::path::PathBuf;

mod db;
mod status_cmd;

#[derive(clap::Subcommand)]
pub enum FlowCommand {
    /// Read, decide and act once on the repository's open pull requests.
    Pass(Args),
    /// Request the same pass now, optionally for one pull request.
    Kick(Args),
    /// Every option of the flow's configuration and conaryd's events and
    /// gate-reuse configurations: their schema, or what a machine's files
    /// set.
    Settings(SettingsArgs),
    /// Pause the repository, or with `--all` the machine: the next decision
    /// stops every worker its PRs have running and starts nothing, until
    /// it's resumed. Paused, the machine's conaryd passes a repository only
    /// while it has work to stop. Needs no conaryd, GitHub, build or deploy,
    /// and is always allowed.
    Pause(PauseArgs),
    /// Lift the repository's pause, or with `--all` the machine's: the next
    /// pass carries on from each PR's saved state. A repository's pause
    /// beneath the machine's stays.
    Resume(TargetArgs),
    /// Every switch in effect (the pause, holds, omitted plugins, the train
    /// off, no person list, no evidence verifier) and the PRs and workers
    /// each one holds; with `--all`, the machine's pause alone. Reads the
    /// data directory and the configuration alone: no GitHub, conaryd, token
    /// or lock.
    Status(StatusArgs),
    /// The flow's operational database, `flow.db` in conaryd's data
    /// directory: its webhook deliveries and mailbox, to look into and
    /// repair by hand while conaryd runs, each change audited with its
    /// reason.
    Db(db::DbArgs),
    /// Write legacy files (`events.json`, `deliveries.json`, open PR records,
    /// and active job sidecars) from `flow.db` for an earlier conaryd: stop
    /// conaryd first. A conaryd with `flow.db` imports them again as it starts.
    ExportLegacy(db::ExportArgs),
}
/// A repository, or with `--all` (or a quoted `'*'`) the whole machine.
#[derive(clap::Args)]
pub struct TargetArgs {
    #[arg(required_unless_present = "all", value_parser = target)]
    repo: Option<Target>,
    /// The machine: every repository its flow runs.
    #[arg(long, conflicts_with = "repo")]
    all: bool,
    /// The flow's data directory (`conaryd`'s `data`).
    #[arg(long, env = "CONARY_DATA")]
    data: Option<PathBuf>,
    /// `conaryd`'s events configuration, used for its `data` directory when `--data` / `CONARY_DATA` isn't set.
    #[arg(long, env = "CONARY_EVENTS_CONFIG")]
    events_config: Option<PathBuf>,
}
#[derive(Clone)]
enum Target {
    Machine,
    Repo(Repo),
}
fn target(s: &str) -> Result<Target, String> {
    match s {
        "*" => Ok(Target::Machine),
        _ => s.parse().map(Target::Repo),
    }
}
impl TargetArgs {
    /// The repository named, or none for the machine.
    fn repo(&self) -> Option<&Repo> {
        match &self.repo {
            Some(Target::Repo(repo)) if !self.all => Some(repo),
            _ => None,
        }
    }
}
#[derive(clap::Args)]
pub struct StatusArgs {
    #[command(flatten)]
    target: TargetArgs,
    /// Focus on one pull request number (open or closed).
    #[arg(conflicts_with_all = ["all", "pr_flag"])]
    pr: Option<u64>,
    /// Focus on one pull request number (open or closed).
    #[arg(long = "pr", conflicts_with_all = ["all", "pr"])]
    pr_flag: Option<u64>,
    /// The repository's flow configuration; resolved from `--events-config`
    /// when omitted, or skipped cleanly if neither is given.
    #[arg(long, env = "CONARY_FLOW_CONFIG")]
    config: Option<PathBuf>,
    /// Optional `conaryd` Unix socket for ledger fallback when
    /// `ledger-index.db` isn't directly readable.
    #[arg(long, env = "CONARY_SOCKET")]
    socket: Option<PathBuf>,
    /// Print JSON (even with `--human`).
    #[arg(long)]
    json: bool,
}
#[derive(clap::Args)]
pub struct PauseArgs {
    #[command(flatten)]
    target: TargetArgs,
    /// Why it's paused, shown in each PR's decision while it is.
    #[arg(long)]
    reason: String,
}
#[derive(clap::Args)]
pub struct SettingsArgs {
    /// Print the schema of all three configurations: each option's type, allowed
    /// values, default, description, whether it starts paid work and
    /// whether it's live. No configuration file is read.
    #[arg(long)]
    schema: bool,
    /// The flow configuration whose options to print, each with its
    /// effective value and whether the file or the default set it.
    #[arg(long, env = "CONARY_FLOW_CONFIG")]
    config: Option<PathBuf>,
    /// conaryd's events configuration whose options to print, the ones that
    /// take effect only at a restart listed apart.
    #[arg(long, env = "CONARY_EVENTS_CONFIG")]
    events_config: Option<PathBuf>,
    /// conaryd's gate-reuse configuration whose options to print, the ones
    /// that take effect only at a restart listed apart.
    #[arg(long, env = "CONARY_GATE_REUSE_CONFIG")]
    gate_reuse_config: Option<PathBuf>,
}
#[derive(clap::Args)]
pub struct Args {
    repo: Repo,
    pr: Option<u64>,
    /// Read and decide only. JSON lines, one complete decision per PR.
    #[arg(long)]
    dry_run: bool,
    /// Mutable state, separate from the append-only ledger (`conaryd`'s `data`).
    #[arg(long, env = "CONARY_DATA")]
    data: Option<PathBuf>,
    /// `conaryd`'s events configuration, used for its `data` directory when `--data` / `CONARY_DATA` isn't set.
    #[arg(long, env = "CONARY_EVENTS_CONFIG")]
    events_config: Option<PathBuf>,
    #[arg(long, env = "CONARY_FLOW_CONFIG")]
    config: PathBuf,
    #[arg(long, env = "CONARY_POLICY")]
    policy: PathBuf,
    #[arg(long, env = "GITHUB_API_URL", default_value = "https://api.github.com")]
    api: String,
    #[arg(long, env = "CONARY_TOKEN_COMMAND", hide_env_values = true)]
    token_command: Option<String>,
    /// Required for train operations or recording negative evidence.
    #[arg(long, env = "CONARY_ANCHOR_REPO")]
    anchor_repo: Option<String>,
}
fn load_runtime(path: &std::path::Path) -> super::Result<Runtime> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let (runtime, _) =
        schema::load::<Runtime>(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(runtime)
}

pub(crate) fn resolve_data(
    data: Option<&std::path::Path>,
    events_config: Option<&std::path::Path>,
) -> super::Result<PathBuf> {
    if let Some(data) = data {
        return Ok(data.to_path_buf());
    }
    if let Some(path) = events_config {
        return Ok(load_runtime(path)?.data);
    }
    Err("pass --data (CONARY_DATA) or --events-config (CONARY_EVENTS_CONFIG) so this command targets conaryd's data directory".into())
}

pub fn run(cli: &super::Cli, command: &FlowCommand) -> super::Result<()> {
    let (is_kick, args) = match command {
        FlowCommand::Settings(args) => return settings(args),
        FlowCommand::Db(args) => return db::run(cli, args),
        FlowCommand::ExportLegacy(args) => return db::export(cli, args),
        FlowCommand::Pause(args) => {
            let data = resolve_data(
                args.target.data.as_deref(),
                args.target.events_config.as_deref(),
            )?;
            let paused = |scope| Pause {
                scope,
                reason: args.reason.clone(),
                at: jobs::now(),
            };
            let paused = match args.target.repo() {
                Some(repo) => {
                    let paused = paused(Scope::Repository);
                    pause::pause(&data, repo, &paused).map_err(own)?;
                    paused
                }
                None => {
                    let paused = paused(Scope::Machine);
                    pause::pause_machine(&data, &paused).map_err(own)?;
                    paused
                }
            };
            println!("{}", serde_json::to_string(&paused)?);
            return Ok(());
        }
        FlowCommand::Resume(args) => {
            let data = resolve_data(args.data.as_deref(), args.events_config.as_deref())?;
            return match args.repo() {
                Some(repo) => pause::resume(&data, repo),
                None => pause::resume_machine(&data),
            }
            .map_err(own);
        }
        FlowCommand::Status(args) => return status_cmd::run(cli, args),
        FlowCommand::Pass(args) => (false, args),
        FlowCommand::Kick(args) => (true, args),
    };
    let ledger = cli.ledger();
    let data = resolve_data(args.data.as_deref(), args.events_config.as_deref())?;
    let dry_run = args.dry_run;
    if is_kick && !dry_run {
        let runtime = if args.data.is_none() {
            args.events_config
                .as_deref()
                .map(load_runtime)
                .transpose()?
        } else {
            None
        };
        if conary_github::events::store::kick_running(
            &data,
            &args.repo,
            runtime.as_ref().map(|r| r.repos.as_slice()),
        )? {
            return Ok(());
        }
    }
    let config = Config::load(&args.config).map_err(own)?;
    let policy = Policy::load(&args.policy)?;
    let tokens: Tokens = super::choose_tokens(
        args.token_command.as_deref(),
        std::env::var("GH_TOKEN").ok().as_deref(),
        std::env::var("GITHUB_TOKEN").ok().as_deref(),
    )?;
    // One pass, which stops at the first rate limit it meets. A real one
    // asks on condition from the flow's answers in its cache, conaryd's,
    // `cache` under `--data` unless `--cache-dir` says otherwise; a dry run
    // writes nothing there. A cache that can't be opened isn't used: every
    // read is asked in full, and the pass goes on.
    let store = (!dry_run)
        .then(|| cache::kept(Cache::open_for(cli.cache_dir.as_deref(), &data), "cn flow"))
        .flatten();
    let api = Api::new(&args.api, tokens)
        .with_store(store.map(|c| c.etags(cache::Scope::Flow)))
        .stopping_at_limits();
    let needs_ledger =
        config.settings.train || config.evidence.is_some() || args.anchor_repo.is_some();
    let mut anchored = if needs_ledger && !dry_run {
        let anchor_repo = args
            .anchor_repo
            .as_deref()
            .ok_or("flow evidence and train operations require --anchor-repo")?;
        let anchored = anchor::open(
            &ledger,
            log::load_signing_key(&log::key_path(&ledger))?,
            &api,
            anchor_repo,
        )?;
        conary_github::flow::remember_anchor(&data, &args.repo, anchor_repo).map_err(own)?;
        Some(anchored)
    } else {
        None
    };
    let observed = if anchored.is_none() {
        Some(super::read(cli, None)?)
    } else {
        None
    };
    // One pass, then this CLI exits: whoever runs it runs the next one.
    let process = jobs::Process {
        worker: std::env::current_exe()?,
        ended: None,
    };
    let pass = Pass {
        config: &config,
        policy: &policy,
        root: &data,
        launcher: &process,
        now: jobs::now(),
        dry_run,
        ledger: observed.as_ref(),
    };
    let reports = pass
        .run(
            &api,
            &args.repo,
            args.pr,
            anchored.as_mut().map(|a| &mut a.store),
        )
        .map_err(|e| -> Box<dyn std::error::Error> { e });
    // Any ledger ops recorded before a per-PR failure still get anchored.
    // A pass that met GitHub's rate limit fails with it, asking nothing
    // more: the next pass's publish anchors its ops.
    if let Some(limit) = api.limited() {
        return Err(limit.into());
    }
    if let Some(anchored) = &mut anchored {
        anchored.publish(&api)?;
    }
    let reports = reports?;
    for report in reports {
        println!("{}", serde_json::to_string(&report)?);
    }
    Ok(())
}

/// `cn flow settings`: one JSON document, keyed by configuration.
fn settings(args: &SettingsArgs) -> super::Result<()> {
    let mut out = serde_json::Map::new();
    if args.schema {
        out.insert("flow".into(), schema::flow().map_err(own)?);
        out.insert("events".into(), schema::events().map_err(own)?);
        out.insert("gate_reuse".into(), schema::reuse().map_err(own)?);
    } else {
        if args.config.is_none() && args.events_config.is_none() && args.gate_reuse_config.is_none()
        {
            return Err("give --schema, or a configuration with --config, --events-config or --gate-reuse-config".into());
        }
        if let Some(path) = &args.config {
            let listing = schema::effective::<Config>(&std::fs::read(path)?).map_err(own)?;
            out.insert("flow".into(), serde_json::to_value(listing)?);
        }
        if let Some(path) = &args.events_config {
            let listing = schema::effective::<Runtime>(&std::fs::read(path)?).map_err(own)?;
            out.insert("events".into(), serde_json::to_value(listing)?);
        }
        if let Some(path) = &args.gate_reuse_config {
            let listing =
                schema::effective::<conary_github::reuse::Settings>(&std::fs::read(path)?)
                    .map_err(own)?;
            out.insert("gate_reuse".into(), serde_json::to_value(listing)?);
        }
    }
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}
/// The library's errors, as this command's.
fn own(e: Box<dyn std::error::Error + Send + Sync>) -> Box<dyn std::error::Error> {
    e
}
