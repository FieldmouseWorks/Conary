//! `cn gate-reuse`: gate reuse asked locally (burrow's `docs/CANON.md`,
//! "Asking locally"). conaryd answers CI's lookup over HTTP; a process on
//! the machine itself asks here, under the same configuration.

use std::collections::BTreeSet;
use std::path::PathBuf;

use clap::Subcommand;
use serde_json::Value;

use conary_core::op::Repo;
use conary_core::{CandidateLookup, Ledger, LedgerIndex, reader};
use conary_github::reuse::{self, Asked};

use crate::{Cli, Result, open_index, public_key};

#[derive(Subcommand)]
pub enum GateReuseCommand {
    /// Whether one check run's CI-attested pass on exactly a tree covers
    /// every named check: prints one JSON line, `{"evidence":"hit","run":
    /// URL}`, or `miss` or `unknown` with its `why`, and exits 0 whatever
    /// the answer. It reads the ledger at --ledger only to find the train's
    /// candidates, and writes nothing.
    Covers {
        /// The machine's gate-reuse configuration, the file conaryd's
        /// lookup reads: whose attestations count, and GitHub's tokens.
        #[arg(long, env = "CONARY_GATE_REUSE_CONFIG")]
        config: PathBuf,
        /// The repository, as owner/name.
        #[arg(long)]
        repo: Repo,
        /// The commit asked about.
        #[arg(long, value_parser = object_id)]
        commit: String,
        /// The tree that commit holds.
        #[arg(long, value_parser = object_id)]
        tree: String,
        /// The checks the pass must cover, by their bare flake check names,
        /// separated by commas.
        #[arg(long, value_delimiter = ',', required = true, num_args = 1.., value_parser = check_name)]
        checks: Vec<String>,
    },
}

/// A full object id, lowercase hex, as GitHub names commits and trees.
fn object_id(said: &str) -> std::result::Result<String, String> {
    if said.len() == 40 && said.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(said.to_owned())
    } else {
        Err("not a full lowercase object id".into())
    }
}

/// A check's name: not empty, and nothing around it.
fn check_name(said: &str) -> std::result::Result<String, String> {
    if said.is_empty() || said.trim() != said {
        Err("a check's name is empty or has spaces around it".into())
    } else {
        Ok(said.to_owned())
    }
}

pub fn run(cli: &Cli, command: &GateReuseCommand) -> Result<()> {
    let GateReuseCommand::Covers {
        config,
        repo,
        commit,
        tree,
        checks,
    } = command;
    let asked = Asked {
        repo: repo.clone(),
        commit: commit.clone(),
        tree: tree.clone(),
        checks: checks.iter().cloned().collect::<BTreeSet<_>>(),
    };
    // Prefer the SQLite WAL index when writable; fall back to streaming
    // `reader::read` only when `--index-dir` is unset and the default dir isn't.
    enum Source {
        Index(LedgerIndex),
        Memory(Ledger),
    }
    impl CandidateLookup for Source {
        fn candidate_commits_for_tree(
            &self,
            repo: &Repo,
            tree: &str,
        ) -> std::result::Result<Vec<String>, String> {
            match self {
                Self::Index(idx) => CandidateLookup::candidate_commits_for_tree(idx, repo, tree),
                Self::Memory(ledger) => ledger.candidate_commits_for_tree(repo, tree),
            }
        }
    }
    let use_index = cli.index_dir.is_some()
        || std::env::var_os("CACHE_DIRECTORY").is_some_and(|v| !v.is_empty());
    let source = if use_index {
        match open_index(cli) {
            Ok(Some(idx)) => Ok(Source::Index(idx)),
            Ok(None) => public_key(cli)
                .and_then(|key| Ok(Source::Memory(reader::read(&cli.ledger(), &key)?)))
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        }
    } else {
        public_key(cli)
            .and_then(|key| Ok(Source::Memory(reader::read(&cli.ledger(), &key)?)))
            .map_err(|e| e.to_string())
    };
    let answer = reuse::covers_as_configured(config, source.as_ref().map_err(Clone::clone), &asked);
    println!("{}", Value::Object(answer.json()));
    Ok(())
}
