//! `cn train`: a repo's train (burrow's `docs/CANON.md`), as the ledger
//! holds it. The flow in conaryd joins, steps and lands it; here it's shown,
//! and a candidate whose gate won't finish is dropped, but not while the
//! machine or its repository is paused.

use clap::Subcommand;
use serde_json::{Value, json};

use conary_core::CandidateId;
use conary_core::ledger::{Candidate, Ledger};
use conary_core::op::Repo;
use std::path::PathBuf;

use conary_core::ChangeId;
use conary_core::LedgerIndex;
use conary_github::flow::pause;
use conary_github::train;

use crate::{Cli, GithubArgs, Result, open_index, read, write_notes, write_train};

#[derive(Subcommand)]
pub enum TrainCommand {
    /// Drop a candidate whose gate won't finish, the stall watchdog's last
    /// word: its changes wait again, as they joined.
    Drop {
        /// The repository, as owner/name.
        repo: Repo,
        candidate: CandidateId,
        /// The flow's data directory, where its pauses are: a drop is
        /// refused while the machine or the repository is paused, or a
        /// pause there doesn't read.
        #[arg(long, env = "CONARY_DATA")]
        data: Option<PathBuf>,
        /// `conaryd`'s events configuration, used for its `data` directory when `--data` / `CONARY_DATA` isn't set.
        #[arg(long, env = "CONARY_EVENTS_CONFIG")]
        events_config: Option<PathBuf>,
        #[command(flatten)]
        github: Box<GithubArgs>,
    },
    #[command(flatten)]
    Query(TrainQuery),
}

/// What `train` reads without writing, which `at` asks too.
#[derive(Subcommand)]
pub enum TrainQuery {
    /// The repo's train as the ledger holds it.
    Show {
        /// The repository, as owner/name.
        repo: Repo,
    },
}

/// A train query's answer, from the ledger as it is or as it stood `at` a
/// time.
pub fn query(cli: &Cli, q: &TrainQuery, at: Option<i64>) -> Result<()> {
    let TrainQuery::Show { repo } = q;
    if at.is_none()
        && let Some(idx) = open_index(cli)?
    {
        if cli.human {
            println!("{}", human_show_indexed(&idx, repo)?);
        } else {
            println!("{}", show_indexed(&idx, repo)?);
        }
        return Ok(());
    }
    let ledger = read(cli, at)?;
    print(cli, show(&ledger, repo), || human_show(&ledger, repo));
    Ok(())
}

pub fn run(cli: &Cli, command: &TrainCommand) -> Result<()> {
    let (repo, candidate, data, events_config, github) = match command {
        TrainCommand::Query(q) => return query(cli, q, None),
        TrainCommand::Drop {
            repo,
            candidate,
            data,
            events_config,
            github,
        } => (repo, candidate, data, events_config, github),
    };
    let data = crate::flow::resolve_data(data.as_deref(), events_config.as_deref())?;
    // Before anything is opened: the anchor's is a read of GitHub.
    pause::refuse(&data, std::slice::from_ref(repo)).map_err(crate::own)?;
    let (mut a, api, config) = write_train(cli, github)?;
    let done =
        match train::drop_candidate_if(&mut a.store, &api, &api, &config, repo, *candidate, || {
            pause::refuse(&data, std::slice::from_ref(repo)).map_err(|e| e.to_string())
        }) {
            Err(err @ train::TrainError::Refused(_)) => return Err(err.into()),
            other => other,
        };
    // What was recorded before a failure is anchored all the same.
    a.publish(&api)?;
    write_notes(&api, &a, github, repo)?;
    done?;
    print(
        cli,
        json!({"candidate": candidate.to_string(), "verdict": "dropped"}),
        || format!("{repo}: candidate {candidate} dropped"),
    );
    Ok(())
}

fn print(cli: &Cli, json: Value, human: impl FnOnce() -> String) {
    if cli.human {
        println!("{}", human());
    } else {
        println!("{json}");
    }
}

fn list(prs: &[u64]) -> String {
    prs.iter()
        .map(|pr| format!("#{pr}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn pr_of(ledger: &Ledger, change: ChangeId) -> u64 {
    ledger.change(change).map_or(0, |c| c.pr)
}

fn candidate(ledger: &Ledger, c: &Candidate) -> Value {
    json!({
        "candidate": c.id.to_string(),
        "state": serde_json::to_value(&c.state).expect("a state serializes"),
        "prs": c.changes.iter().map(|m| pr_of(ledger, m.change)).collect::<Vec<_>>(),
        "landed": c.landed.iter().map(|id| pr_of(ledger, *id)).collect::<Vec<_>>(),
        "base": c.base.to_string(),
        "commit": c.commit.to_string(),
        "of": c.of.map(|id| id.to_string()),
        "alone": c.alone,
        "same_tree": c.same_tree(),
    })
}

fn show(ledger: &Ledger, repo: &Repo) -> Value {
    let Some(t) = ledger.train(repo) else {
        return json!({"joined": [], "in_flight": null, "red_alone": [], "candidates": []});
    };
    json!({
        "joined": t.joined().iter().map(|m| json!({
            "pr": pr_of(ledger, m.change),
            "change": m.change.to_string(),
            "revision": m.revision.to_string(),
            "alone": t.alone(m.change),
        })).collect::<Vec<_>>(),
        "in_flight": t.in_flight().map(|id| id.to_string()),
        // A train with any of these has a step to take however idle it is.
        "red_alone": ledger.red_alone(repo).iter()
            .filter_map(|id| ledger.candidate(*id))
            .map(|c| pr_of(ledger, c.changes[0].change))
            .collect::<Vec<_>>(),
        "candidates": t.candidates().iter()
            .filter_map(|id| ledger.candidate(*id))
            .map(|c| candidate(ledger, c))
            .collect::<Vec<_>>(),
    })
}

fn human_show(ledger: &Ledger, repo: &Repo) -> String {
    let Some(t) = ledger.train(repo) else {
        return format!("{repo}: no train");
    };
    let joined: Vec<u64> = t.joined().iter().map(|m| pr_of(ledger, m.change)).collect();
    let mut lines = vec![format!("{repo}: in the train {}", list(&joined))];
    for c in t.candidates().iter().filter_map(|id| ledger.candidate(*id)) {
        let prs: Vec<u64> = c.changes.iter().map(|m| pr_of(ledger, m.change)).collect();
        let state = serde_json::to_value(&c.state).expect("a state serializes");
        let state = state["state"].as_str().unwrap_or_default().to_owned();
        lines.push(format!("  {} {state:<8} {}", c.id, list(&prs)));
    }
    lines.join("\n")
}

fn pr_of_indexed(idx: &LedgerIndex, change: ChangeId) -> Result<u64> {
    Ok(idx.change(change)?.map_or(0, |c| c.pr))
}

fn show_indexed(idx: &LedgerIndex, repo: &Repo) -> Result<Value> {
    let Some(t) = idx.train(repo)? else {
        return Ok(json!({"joined": [], "in_flight": null, "red_alone": [], "candidates": []}));
    };
    let mut red_alone = Vec::new();
    for id in idx.red_alone(repo)? {
        if let Some(c) = idx.candidate(id)? {
            red_alone.push(pr_of_indexed(idx, c.changes[0].change)?);
        }
    }
    let mut candidates = Vec::new();
    for &id in t.candidates() {
        if let Some(c) = idx.candidate(id)? {
            let mut prs = Vec::with_capacity(c.changes.len());
            for m in &c.changes {
                prs.push(pr_of_indexed(idx, m.change)?);
            }
            let mut landed = Vec::with_capacity(c.landed.len());
            for &cid in &c.landed {
                landed.push(pr_of_indexed(idx, cid)?);
            }
            candidates.push(json!({
                "candidate": c.id.to_string(),
                "state": serde_json::to_value(&c.state).expect("a state serializes"),
                "prs": prs,
                "landed": landed,
                "base": c.base.to_string(),
                "commit": c.commit.to_string(),
                "of": c.of.map(|id| id.to_string()),
                "alone": c.alone,
                "same_tree": c.same_tree(),
            }));
        }
    }
    let mut joined = Vec::with_capacity(t.joined().len());
    for m in t.joined() {
        joined.push(json!({
            "pr": pr_of_indexed(idx, m.change)?,
            "change": m.change.to_string(),
            "revision": m.revision.to_string(),
            "alone": t.alone(m.change),
        }));
    }
    Ok(json!({
        "joined": joined,
        "in_flight": t.in_flight().map(|id| id.to_string()),
        "red_alone": red_alone,
        "candidates": candidates,
    }))
}

fn human_show_indexed(idx: &LedgerIndex, repo: &Repo) -> Result<String> {
    let Some(t) = idx.train(repo)? else {
        return Ok(format!("{repo}: no train"));
    };
    let mut joined = Vec::with_capacity(t.joined().len());
    for m in t.joined() {
        joined.push(pr_of_indexed(idx, m.change)?);
    }
    let mut lines = vec![format!("{repo}: in the train {}", list(&joined))];
    for &id in t.candidates() {
        if let Some(c) = idx.candidate(id)? {
            let mut prs = Vec::with_capacity(c.changes.len());
            for m in &c.changes {
                prs.push(pr_of_indexed(idx, m.change)?);
            }
            let state = serde_json::to_value(&c.state).expect("a state serializes");
            let state = state["state"].as_str().unwrap_or_default().to_owned();
            lines.push(format!("  {} {state:<8} {}", c.id, list(&prs)));
        }
    }
    Ok(lines.join("\n"))
}
