//! `cn flow db` and `cn flow export-legacy`: the flow's operational
//! database, `flow.db` in conaryd's data directory (conary-github's
//! `events::store`), to look into and repair by hand while conaryd runs,
//! and to hand back to a conaryd from before it. Each change is one
//! transaction with its audit row, and needs a reason.

use std::path::PathBuf;

use clap::Subcommand;
use serde_json::{Value, json};

use conary_core::op::Repo;
use conary_github::events::store::{FlowDb, Why};

use crate::{Cli, Result};

/// Which data directory, and how to print.
#[derive(clap::Args)]
pub struct DataArgs {
    /// The flow's data directory (`conaryd`'s `data`).
    #[arg(long, env = "CONARY_DATA", global = true)]
    data: Option<PathBuf>,
    /// `conaryd`'s events configuration, used for its `data` directory when `--data` / `CONARY_DATA` isn't set.
    #[arg(long, env = "CONARY_EVENTS_CONFIG", global = true)]
    events_config: Option<PathBuf>,
    /// One line of JSON, even with --human (JSON is the default).
    #[arg(long, global = true)]
    json: bool,
}

#[derive(clap::Args)]
pub struct DbArgs {
    #[command(flatten)]
    target: DataArgs,
    #[command(subcommand)]
    command: DbCommand,
}

#[derive(clap::Args)]
pub struct ExportArgs {
    #[command(flatten)]
    target: DataArgs,
    /// Write over legacy files already there.
    #[arg(long)]
    force: bool,
    /// Why it's handed back, kept in its audit row.
    #[arg(long, default_value = "handed back to an earlier conaryd")]
    reason: String,
}

#[derive(Subcommand)]
pub enum DbCommand {
    /// Where flow.db is, its schema, how many rows of each it holds, the
    /// rate limit and machine pause it keeps, and its files' sizes.
    Status,
    /// The mailbox of repositories whose passes run.
    Mailbox {
        #[command(subcommand)]
        command: MailboxCommand,
    },
    /// The webhook deliveries already taken.
    Deliveries {
        #[command(subcommand)]
        command: DeliveriesCommand,
    },
    /// Per-PR flow records kept in flow.db.
    Records {
        #[command(subcommand)]
        command: RecordsCommand,
    },
    /// Worker job records kept in flow.db.
    Jobs {
        #[command(subcommand)]
        command: JobsCommand,
    },
    /// Move the write-ahead log into the database and truncate it, then
    /// give free pages back to the file system.
    Checkpoint(Reason),
    /// The audit of every change by hand or import, newest first.
    Audit {
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
}

#[derive(Subcommand)]
pub enum MailboxCommand {
    /// The whole mailbox, decoded, in the shape `events.json` kept it.
    Show {
        /// Only this repository's.
        #[arg(long)]
        repo: Option<Repo>,
    },
    /// Drop a repository's recovery after a failed pass: its retry runs at
    /// once, and its count of failed passes starts again.
    ClearRecovery {
        repo: Repo,
        #[command(flatten)]
        reason: Reason,
    },
    /// Drop the hold GitHub's rate limit put on every repository.
    ClearLimit(Reason),
    /// Take a repository off running so its pass runs again, as conaryd
    /// does for every one as it starts. Refused while conaryd runs.
    UnstickRunning {
        repo: Repo,
        #[command(flatten)]
        reason: Reason,
    },
}

#[derive(Subcommand)]
pub enum DeliveriesCommand {
    /// Drop the deliveries a day old now, as conaryd does in batches.
    Prune(Reason),
    /// Drop every delivery: a redelivery of one is taken again.
    Clear(Reason),
}

#[derive(Subcommand)]
pub enum RecordsCommand {
    /// List PR records (open by default, or all with `--all`).
    List {
        /// Only this repository's.
        #[arg(long)]
        repo: Option<Repo>,
        /// Include closed PR records.
        #[arg(long)]
        all: bool,
    },
    /// Show one PR record in full.
    Show { repo: Repo, pr: u64 },
    /// Mark a closed PR record open again so the next pass visits it.
    Reopen {
        repo: Repo,
        pr: u64,
        #[command(flatten)]
        reason: Reason,
    },
    /// Delete a PR record (refused while active jobs or live workers remain).
    Delete {
        repo: Repo,
        pr: u64,
        #[command(flatten)]
        reason: Reason,
    },
    /// Prune closed PR records older than `--older-than-days` (default 14).
    Prune {
        #[arg(long, default_value_t = 14)]
        older_than_days: u64,
        #[command(flatten)]
        reason: Reason,
    },
}

#[derive(Subcommand)]
pub enum JobsCommand {
    /// List worker jobs, newest first.
    List {
        /// Only this repository's.
        #[arg(long)]
        repo: Option<Repo>,
        /// Only this PR's.
        #[arg(long)]
        pr: Option<u64>,
        /// Only jobs in this state (running, done, failed, cancelled, timed_out).
        #[arg(long)]
        state: Option<String>,
    },
    /// Show one job in full (`OWNER/REPO#PR-SEQ`), including log tail.
    Show { job_id: String },
    /// Cancel an active job (`OWNER/REPO#PR-SEQ`).
    Cancel {
        job_id: String,
        #[command(flatten)]
        reason: Reason,
    },
    /// Delete a finished job (`OWNER/REPO#PR-SEQ`; refused while active or open).
    Delete {
        job_id: String,
        #[command(flatten)]
        reason: Reason,
    },
    /// Prune finished jobs older than `--older-than-days` (default 14).
    Prune {
        #[arg(long, default_value_t = 14)]
        older_than_days: u64,
        #[command(flatten)]
        reason: Reason,
    },
}

#[derive(clap::Args)]
pub struct Reason {
    /// Why it's changed, kept in its audit row: one line. Every change
    /// needs one.
    #[arg(long)]
    reason: String,
}

impl DataArgs {
    fn open(&self) -> Result<FlowDb> {
        let data = super::resolve_data(self.data.as_deref(), self.events_config.as_deref())?;
        Ok(FlowDb::open(&data)?)
    }
}

fn why(reason: &str) -> Result<Why> {
    Ok(Why::new(&crate::cache_cmd::actor(), reason)?)
}

/// Prints `result` for the database at `db`: one line of JSON, or for
/// people, indented.
fn print(cli: &Cli, args: &DataArgs, db: &FlowDb, result: Value) -> Result<()> {
    let out = json!({"flow_db": db.path().display().to_string(), "result": result});
    if cli.human && !args.json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("{out}");
    }
    Ok(())
}

/// `cn flow db`.
pub fn run(cli: &Cli, args: &DbArgs) -> Result<()> {
    let mut db = args.target.open()?;
    let result = match &args.command {
        DbCommand::Status => serde_json::to_value(db.status()?)?,
        DbCommand::Mailbox { command } => match command {
            MailboxCommand::Show { repo } => {
                let repo = repo.as_ref().map(ToString::to_string);
                serde_json::to_value(db.mailbox(repo.as_deref())?)?
            }
            MailboxCommand::ClearRecovery { repo, reason } => {
                let cleared = db.clear_recovery(&repo.to_string(), &why(&reason.reason)?)?;
                json!({"cleared": cleared})
            }
            MailboxCommand::ClearLimit(reason) => {
                json!({"cleared_until": db.clear_limit(&why(&reason.reason)?)?})
            }
            MailboxCommand::UnstickRunning { repo, reason } => {
                db.unstick_running(&repo.to_string(), &why(&reason.reason)?)?;
                json!({"pending": repo.to_string()})
            }
        },
        DbCommand::Deliveries { command } => match command {
            DeliveriesCommand::Prune(reason) => {
                json!({"pruned": db.prune_deliveries(&why(&reason.reason)?)?})
            }
            DeliveriesCommand::Clear(reason) => {
                json!({"cleared": db.clear_deliveries(&why(&reason.reason)?)?})
            }
        },
        DbCommand::Records { command } => match command {
            RecordsCommand::List { repo, all } => {
                let repo = repo.as_ref().map(ToString::to_string);
                serde_json::to_value(db.list_records(repo.as_deref(), *all)?)?
            }
            RecordsCommand::Show { repo, pr } => {
                serde_json::to_value(db.show_record(&repo.to_string(), *pr)?)?
            }
            RecordsCommand::Reopen { repo, pr, reason } => {
                db.reopen_record(&repo.to_string(), *pr, &why(&reason.reason)?)?;
                json!({"reopened": format!("{repo}#{pr}")})
            }
            RecordsCommand::Delete { repo, pr, reason } => {
                db.delete_record(&repo.to_string(), *pr, &why(&reason.reason)?)?;
                json!({"deleted": format!("{repo}#{pr}")})
            }
            RecordsCommand::Prune {
                older_than_days,
                reason,
            } => {
                json!({"pruned": db.prune_records(*older_than_days, &why(&reason.reason)?)?})
            }
        },
        DbCommand::Jobs { command } => match command {
            JobsCommand::List { repo, pr, state } => {
                let repo = repo.as_ref().map(ToString::to_string);
                serde_json::to_value(db.list_jobs(repo.as_deref(), *pr, state.as_deref())?)?
            }
            JobsCommand::Show { job_id } => serde_json::to_value(db.show_job(job_id)?)?,
            JobsCommand::Cancel { job_id, reason } => {
                db.cancel_job(job_id, &why(&reason.reason)?)?;
                json!({"cancelled": job_id})
            }
            JobsCommand::Delete { job_id, reason } => {
                db.delete_job(job_id, &why(&reason.reason)?)?;
                json!({"deleted": job_id})
            }
            JobsCommand::Prune {
                older_than_days,
                reason,
            } => {
                json!({"pruned": db.prune_jobs(*older_than_days, &why(&reason.reason)?)?})
            }
        },
        DbCommand::Checkpoint(reason) => {
            serde_json::to_value(db.checkpoint(&why(&reason.reason)?)?)?
        }
        DbCommand::Audit { limit } => serde_json::to_value(db.audit(*limit)?)?,
    };
    print(cli, &args.target, &db, result)
}

/// `cn flow export-legacy`.
pub fn export(cli: &Cli, args: &ExportArgs) -> Result<()> {
    let mut db = args.target.open()?;
    let exported = db.export_legacy(args.force, &why(&args.reason)?)?;
    print(cli, &args.target, &db, serde_json::to_value(exported)?)
}
