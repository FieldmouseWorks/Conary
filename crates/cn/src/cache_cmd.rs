//! `cn cache`: GitHub's answers and merge bases kept in `cache.db`
//! (conary-github's `cache`), to look into and repair by hand while
//! conaryd and `cn` use it. Each change is one transaction with its audit
//! row, and needs a reason.

use std::path::{Path, PathBuf};

use clap::{Subcommand, ValueEnum};
use serde_json::json;

use conary_core::op::Repo;
use conary_github::cache::{self, Audit, Cache, Scope, Table};

use crate::{Cli, Result};

/// Which cache: the flow's, under `--data` or the events configuration's
/// `data`, when either is given, else the ledger writer's. `--cache-dir`
/// (`CONARY_CACHE_DIR`) names it outright.
#[derive(clap::Args)]
pub struct CacheArgs {
    /// The flow's data directory: its cache is `cache` in it, unless
    /// `--cache-dir` says otherwise.
    #[arg(long, env = "CONARY_DATA")]
    data: Option<PathBuf>,
    /// `conaryd`'s events configuration, used for its `data` directory when `--data` / `CONARY_DATA` isn't set.
    #[arg(long, env = "CONARY_EVENTS_CONFIG")]
    events_config: Option<PathBuf>,
    #[command(subcommand)]
    command: CacheCommand,
}

#[derive(Subcommand)]
pub enum CacheCommand {
    /// Where the cache is, its schema and limits, and what it holds.
    Stats,
    /// The entries, most recently used first: their keys and sizes, never
    /// a body.
    List {
        #[arg(value_enum)]
        table: Which,
        /// Only this scope's etag entries.
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// One entry. Looking isn't a use: it doesn't keep it longer.
    Get {
        #[command(subcommand)]
        what: Entry,
    },
    /// Drop one entry: its next read asks GitHub in full. There's no
    /// setting one by hand: only GitHub's answers are kept.
    Delete {
        #[command(subcommand)]
        what: Entry,
    },
    /// Drop the etag entries past their TTL and over the cap now, as
    /// upkeep does at each open and pass.
    Prune {
        #[command(flatten)]
        why: Why,
    },
    /// Empty the etags, the merge bases, or both. The audit stays.
    Clear {
        #[arg(value_enum, default_value_t = Which::All)]
        table: Which,
        #[command(flatten)]
        why: Why,
    },
    /// The audit of every change by hand, newest first.
    Audit {
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
}

#[derive(Subcommand)]
pub enum Entry {
    /// A scope's answer for a URL.
    Etag {
        #[arg(value_enum)]
        scope: ScopeArg,
        url: String,
        /// For `get`: its body too, as text.
        #[arg(long)]
        body: bool,
        #[command(flatten)]
        why: Why,
    },
    /// The merge base of two commits in a repository, in any spelling of
    /// its name.
    MergeBase {
        repo: Repo,
        base: String,
        head: String,
        #[command(flatten)]
        why: Why,
    },
}

#[derive(clap::Args)]
pub struct Why {
    /// Why it's changed, kept in its audit row: one line. Every change
    /// needs one.
    #[arg(long)]
    reason: Option<String>,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum ScopeArg {
    Ledger,
    Flow,
}

impl From<ScopeArg> for Scope {
    fn from(s: ScopeArg) -> Self {
        match s {
            ScopeArg::Ledger => Scope::Ledger,
            ScopeArg::Flow => Scope::Flow,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Which {
    Etags,
    MergeBases,
    All,
}

impl From<Which> for Table {
    fn from(w: Which) -> Self {
        match w {
            Which::Etags => Table::Etags,
            Which::MergeBases => Table::MergeBases,
            Which::All => Table::All,
        }
    }
}

/// Who's changing the cache: the login the environment names, and the uid
/// this runs as, which it can't choose.
pub(crate) fn actor() -> String {
    let login = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "?".into());
    format!("{login} (uid {})", rustix::process::getuid().as_raw())
}

/// The cache `args` name.
fn open(cli: &Cli, args: &CacheArgs) -> Result<Cache> {
    let home = if args.data.is_some() || args.events_config.is_some() {
        crate::flow::resolve_data(args.data.as_deref(), args.events_config.as_deref())?
    } else {
        cli.ledger()
    };
    open_in(cli.cache_dir.as_deref(), &home)
}

/// The cache in `given`, or beside `home`: refused when there's none
/// there, so a mistyped directory isn't made one.
fn open_in(given: Option<&Path>, home: &Path) -> Result<Cache> {
    let dir = Cache::dir(given, home);
    if !dir.join(cache::DB).is_file() {
        return Err(Box::new(cache::CacheError::Refused(format!(
            "no cache in {}: check --cache-dir, --data or the ledger",
            dir.display()
        ))));
    }
    Cache::open(&dir).map_err(|e| format!("the cache in {}: {e}", dir.display()).into())
}

pub fn run(cli: &Cli, args: &CacheArgs) -> Result<()> {
    let cache = open(cli, args)?;
    let audit = |why: &Why| match &why.reason {
        Some(reason) => Audit::new(&actor(), reason),
        None => Err(cache::CacheError::Refused(
            "a change to the cache needs a reason: --reason".into(),
        )),
    };
    let out = match &args.command {
        CacheCommand::Stats => serde_json::to_value(cache.stats()?)?,
        CacheCommand::List {
            table,
            scope,
            limit,
        } => {
            let etags = (*table != Which::MergeBases)
                .then(|| cache.etag_entries(scope.map(Scope::from), *limit))
                .transpose()?;
            let merge_bases = (*table != Which::Etags)
                .then(|| cache.merge_base_entries(*limit))
                .transpose()?;
            json!({"etags": etags, "merge_bases": merge_bases})
        }
        CacheCommand::Get { what } => match what {
            Entry::Etag {
                scope, url, body, ..
            } => match cache.etag_entry((*scope).into(), url)? {
                Some((entry, kept)) => {
                    let mut out = serde_json::to_value(entry)?;
                    if *body {
                        out["body"] = json!(String::from_utf8_lossy(&kept));
                    }
                    out
                }
                None => return Err(missing()),
            },
            Entry::MergeBase {
                repo, base, head, ..
            } => match cache.merge_base_entry(repo, base, head)? {
                Some(entry) => serde_json::to_value(entry)?,
                None => return Err(missing()),
            },
        },
        CacheCommand::Delete { what } => {
            let deleted = match what {
                Entry::Etag {
                    scope, url, why, ..
                } => cache.delete_etag((*scope).into(), url, &audit(why)?)?,
                Entry::MergeBase {
                    repo,
                    base,
                    head,
                    why,
                } => cache.delete_merge_base(repo, base, head, &audit(why)?)?,
            };
            json!({"deleted": deleted})
        }
        CacheCommand::Prune { why } => serde_json::to_value(cache.prune(&audit(why)?)?)?,
        CacheCommand::Clear { table, why } => {
            serde_json::to_value(cache.clear((*table).into(), &audit(why)?)?)?
        }
        CacheCommand::Audit { limit } => serde_json::to_value(cache.audit_entries(*limit)?)?,
    };
    let out = json!({"cache": cache.path().display().to_string(), "result": out});
    if cli.human {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("{out}");
    }
    Ok(())
}

/// The cache holds no such entry: nothing was done.
fn missing() -> Box<dyn std::error::Error> {
    Box::new(cache::CacheError::Refused(
        "the cache holds no such entry".into(),
    ))
}
