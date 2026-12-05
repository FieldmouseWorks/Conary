//! Human-readable rendering and execution for unified local `cn flow status`.

use conary_github::events::Runtime;
use conary_github::events::store::status::{self, UnifiedStatus};
use conary_github::flow::{Config, jobs, pause, schema};

use super::{StatusArgs, own, resolve_data};
use crate::{Cli, Result};

pub(super) fn run(cli: &Cli, args: &StatusArgs) -> Result<()> {
    let data = resolve_data(
        args.target.data.as_deref(),
        args.target.events_config.as_deref(),
    )?;
    let Some(repo) = args.target.repo() else {
        let pause = pause::read_machine(&data).map_err(own)?;
        if cli.human && !args.json {
            match pause {
                Some(p) => println!("machine paused at {}: {}", p.at, p.reason),
                None => println!("machine not paused"),
            }
        } else {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "pause": pause }))?
            );
        }
        return Ok(());
    };

    let config = match &args.config {
        Some(path) => Some(Config::load(path).map_err(own)?),
        None => resolve_config_from_events(args.target.events_config.as_deref(), repo),
    };
    let index_dir = cli.index_dir();
    let pr = args.pr.or(args.pr_flag);
    let unified = status::inspect(&status::Query {
        data: &data,
        repo,
        pr,
        config: config.as_ref(),
        index_dir: Some(&index_dir),
        socket: args.socket.as_deref().map(|path| status::Socket {
            path,
            budget: status::SOCKET_BUDGET,
        }),
        now: jobs::now(),
    })?;

    if cli.human && !args.json {
        print_human(&unified);
    } else {
        println!("{}", serde_json::to_string_pretty(&unified)?);
    }
    Ok(())
}

fn resolve_config_from_events(
    events_config: Option<&std::path::Path>,
    repo: &conary_core::op::Repo,
) -> Option<Config> {
    let path = events_config?;
    let bytes = std::fs::read(path).ok()?;
    let (runtime, _) = schema::load::<Runtime>(&bytes).ok()?;
    let flow_path = runtime.flow_config.of(repo).ok()?;
    Config::load(flow_path).ok()
}

fn print_human(s: &UnifiedStatus) {
    println!(
        "{} (last pass: {}, ledger: {:?})",
        s.base.repo,
        s.last_pass_at
            .map_or_else(|| "never".into(), |at| at.to_string()),
        s.ledger_source
    );
    if !s.base.switches.is_empty() {
        let names: Vec<String> = s
            .base
            .switches
            .iter()
            .map(|sw| format!("{:?} ({} PRs)", sw.switch, sw.prs.len()))
            .collect();
        println!("  switches: {}", names.join(", "));
    }
    if let Some(mb) = &s.mailbox {
        let mut parts = Vec::new();
        if mb.running {
            parts.push("running".into());
        }
        if mb.pending {
            parts.push("pending".into());
        }
        if let Some(r) = &mb.recovery {
            parts.push(format!(
                "recovery retry in {}s (attempts: {})",
                r.retry_in_secs, r.attempts
            ));
        }
        if let Some(secs) = mb.limited_in_secs {
            parts.push(format!("rate-limited for {secs}s"));
        }
        if !parts.is_empty() {
            println!("  mailbox: {}", parts.join("; "));
        }
    }
    if let Some(train) = &s.train {
        let seated: Vec<String> = train.seated_prs.iter().map(|n| format!("#{n}")).collect();
        let cand = train
            .in_flight
            .as_ref()
            .map_or_else(|| "none".into(), |c| format!("{} ({})", c.id, c.state));
        println!(
            "  train: seated [{}], candidate {}",
            seated.join(", "),
            cand
        );
    }
    for pr in &s.details {
        let state = if pr.open { "open" } else { "closed" };
        let stage = pr.stage.map_or_else(|| "-".into(), |st| format!("{st:?}"));
        let class = pr.class.map_or_else(|| "-".into(), |c| format!("{c:?}"));
        let raises = if pr.raises.is_empty() {
            String::new()
        } else {
            format!(" [raises: {}]", pr.raises.join(", "))
        };
        println!("  #{} ({state}) stage={stage} class={class}{raises}", pr.pr);
        if let Some(step) = &pr.step {
            println!("    step: {step:?}");
        }
        if let Some(why) = &pr.why_waiting {
            println!("    why: {why}");
        }
        if let Some(t) = &pr.train {
            println!(
                "    train: seat_ahead={:?} in_candidate={} held_out={:?}",
                t.seat_ahead, t.in_candidate, t.held_out
            );
        }
        for job in &pr.jobs {
            println!(
                "    job {}: {} state={} alive={} waited={}s deadline_in={:?}s",
                job.job_id, job.purpose, job.state, job.alive, job.waited, job.deadline_in_secs
            );
        }
        if !pr.degraded.is_empty() {
            println!("    degraded: {}", pr.degraded.len());
        }
        if let Some(r) = &pr.retry {
            println!(
                "    retry: kind={:?} in={:?}s wake_in={:?}s",
                r.kind, r.in_secs, r.mailbox_wake_in_secs
            );
        }
    }
}
