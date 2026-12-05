//! `cn search`: full-text search over change intents via `ledger-index.db` FTS5.

use clap::ValueEnum;

use conary_core::LedgerIndex;
use conary_core::index::SearchFilter;
use conary_core::ledger::Status;
use conary_core::op::Repo;

use crate::{Cli, Result, public_key, word};

#[derive(Clone, Copy, ValueEnum)]
pub enum StatusArg {
    Open,
    Closed,
    Landed,
    Reverted,
}

impl From<StatusArg> for Status {
    fn from(s: StatusArg) -> Self {
        match s {
            StatusArg::Open => Status::Open,
            StatusArg::Closed => Status::Closed,
            StatusArg::Landed => Status::Landed,
            StatusArg::Reverted => Status::Reverted,
        }
    }
}

#[derive(clap::Args)]
pub struct SearchArgs {
    /// Full-text search query over change intents (summary, body, task).
    pub query: String,
    /// Only matches in this repository (owner/name).
    #[arg(long)]
    pub repo: Option<Repo>,
    /// Only matches with this status.
    #[arg(long, value_enum)]
    pub status: Option<StatusArg>,
    /// Maximum number of matches to return.
    #[arg(long, default_value_t = 50)]
    pub limit: usize,
    /// Emit JSON output (default unless --human is set).
    #[arg(long)]
    pub json: bool,
}

pub fn run(cli: &Cli, args: &SearchArgs) -> Result<()> {
    let as_json = args.json || !cli.human;
    let key = public_key(cli)?;
    let idx = LedgerIndex::open(&cli.ledger(), &cli.index_dir(), key)?;
    let filter = SearchFilter {
        repo: args.repo.clone(),
        status: args.status.map(Status::from),
        limit: args.limit,
    };
    let hits = idx.search(&args.query, &filter)?;
    if as_json {
        println!("{}", serde_json::to_string(&hits)?);
    } else {
        for hit in &hits {
            let status = word(hit.status);
            let summary = hit.summary.as_deref().unwrap_or("");
            println!(
                "{}#{} {status:<8} {} {summary}",
                hit.repo, hit.pr, hit.author.login
            );
            if !hit.snippet.is_empty() {
                println!("  {}", hit.snippet);
            }
        }
    }
    Ok(())
}
