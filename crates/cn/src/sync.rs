//! `cn sync`: brings repositories up to date on one open of the ledger
//! ([`ingest::sync_all`]), and says how each one ended as it ends, the way
//! `Command::Sync`'s help says.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use conary_core::log;
use conary_core::op::Repo;
use conary_github::anchor;
use conary_github::api::unavailable;
use conary_github::ingest::{self, Ended, Target};

use super::{Cli, GithubArgs, Result, links, writer};

/// The repositories or owners a sync didn't finish.
#[derive(Debug)]
pub(crate) struct Unsynced {
    /// Each one, and what stopped it.
    each: Vec<(String, String)>,
    /// Whether one failed, not just found GitHub unavailable.
    failed: bool,
}

impl Unsynced {
    /// Whether GitHub being unavailable is all that stopped them: running
    /// it again later is the whole fix.
    pub(crate) fn unavailable(&self) -> bool {
        !self.failed
    }
}

impl std::fmt::Display for Unsynced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let each: Vec<String> = self
            .each
            .iter()
            .map(|(target, why)| format!("{target}: {why}"))
            .collect();
        f.write_str(&each.join("\n"))
    }
}

impl std::error::Error for Unsynced {}

pub(crate) fn run(
    cli: &Cli,
    repos: &[Repo],
    owners: &[String],
    init_if_missing: bool,
    github: &GithubArgs,
    reconcile_outside_since: Option<i64>,
) -> Result<()> {
    let cleaned_owners: Vec<&str> = owners
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|o| !o.is_empty())
        .collect();
    if repos.is_empty() && cleaned_owners.is_empty() {
        return Err("give at least one repository or --owner".into());
    }

    let (api, config) = writer(cli, github, reconcile_outside_since)?;
    let ledger = cli.ledger();
    if init_if_missing && !ledger.join("anchor").exists() {
        anchor::init(
            &ledger,
            &log::key_path(&ledger),
            &api,
            &github.remote.anchor_repo,
        )?;
    }

    let mut unsynced = Unsynced {
        each: Vec::new(),
        failed: false,
    };

    let mut seen = BTreeSet::new();
    let mut all_repos = Vec::new();
    for repo in repos {
        seen.insert(repo.to_string().to_ascii_lowercase());
        all_repos.push(repo.clone());
    }
    for owner in cleaned_owners {
        match api.owner_repos(owner) {
            Ok(found) => {
                for repo in found {
                    if seen.insert(repo.to_string().to_ascii_lowercase()) {
                        all_repos.push(repo);
                    }
                }
            }
            Err(e) => {
                eprintln!("couldn't list {owner}'s repos: {e}");
                if !e.unavailable {
                    unsynced.failed = true;
                }
                unsynced.each.push((owner.to_owned(), e.to_string()));
            }
        }
    }

    if all_repos.is_empty() {
        return if unsynced.each.is_empty() {
            Ok(())
        } else {
            Err(unsynced.into())
        };
    }

    let targets: Vec<Target> = all_repos
        .iter()
        .map(|repo| Target {
            repo: repo.clone(),
            links: links(github, repo),
        })
        .collect();
    let mut tell = |repo: &Repo, ended: &Ended, stopped: bool| {
        let line = match ended {
            Ended::Done(got) => {
                for refused in &got.refused {
                    eprintln!("{repo}: {refused}");
                }
                if cli.human {
                    let recorded: usize = got.ingested.iter().map(|g| g.recorded).sum();
                    println!("{repo}: {} PRs, {recorded} new ops", got.ingested.len());
                    return;
                }
                let prs: Vec<Value> = got
                    .ingested
                    .iter()
                    .map(|g| {
                        json!({
                            "change": g.change.to_string(),
                            "pr": g.pr,
                            "url": repo.pull_url(g.pr),
                            "recorded": g.recorded,
                        })
                    })
                    .collect();
                let refused: Vec<Value> = got
                    .refused
                    .iter()
                    .map(|r| json!({"pr": r.pr, "why": r.to_string()}))
                    .collect();
                json!({"repo": repo.to_string(), "outcome": "done", "prs": prs, "refused": refused})
            }
            Ended::Unavailable(why) | Ended::Failed(why) => {
                let outcome = if matches!(ended, Ended::Unavailable(_)) {
                    "unavailable"
                } else {
                    unsynced.failed = true;
                    "failed"
                };
                unsynced.each.push((repo.to_string(), why.clone()));
                if cli.human {
                    println!("{repo}: {outcome}: {why}");
                    return;
                }
                let mut line = json!({"repo": repo.to_string(), "outcome": outcome, "error": why});
                if stopped {
                    line["stopped"] = json!(true);
                }
                line
            }
        };
        println!("{line}");
    };
    let passed = ingest::sync_all(
        &ledger,
        api.cache(),
        &github.remote.anchor_repo,
        &api,
        &config,
        &targets,
        |repo, ended| tell(repo, &ended, false),
    );
    if let Err(stopped) = passed {
        let why = format!("not synced: the pass stopped: {}", stopped.error);
        let ended = if unavailable(&stopped) {
            Ended::Unavailable(why)
        } else {
            Ended::Failed(why)
        };
        for repo in &stopped.unsynced {
            tell(repo, &ended, true);
        }
    }
    if unsynced.each.is_empty() {
        Ok(())
    } else {
        Err(unsynced.into())
    }
}
