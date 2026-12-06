//! Human-readable rendering and execution for unified local `cn flow status`.

use std::fmt::Write as _;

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
        index_dir: &index_dir,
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
    print!("{}", format_human(s));
}

fn format_human(s: &UnifiedStatus) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} (last pass: {}, ledger: {})",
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
        let _ = writeln!(out, "  switches: {}", names.join(", "));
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
            let _ = writeln!(out, "  mailbox: {}", parts.join("; "));
        }
    }
    match (&s.train, &s.train_unread) {
        (Some(train), unread) => {
            let seated: Vec<String> = train.seated_prs.iter().map(|n| format!("#{n}")).collect();
            let cand = train
                .in_flight
                .as_ref()
                .map_or_else(|| "none".into(), |c| format!("{} ({})", c.id, c.state));
            let unread = unread
                .as_ref()
                .map_or_else(String::new, |why| format!(" [unread: {why}]"));
            let _ = writeln!(
                out,
                "  train: seated [{}], candidate {}{unread}",
                seated.join(", "),
                cand
            );
        }
        (None, Some(why)) => {
            let _ = writeln!(out, "  train: unread ({why})");
        }
        (None, None) => {}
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
        let unread = pr
            .ledger_unread
            .as_ref()
            .map_or_else(String::new, |why| format!(" [ledger unread: {why}]"));
        let _ = writeln!(
            out,
            "  #{} ({state}) stage={stage} class={class}{raises}{unread}",
            pr.pr
        );
        if let Some(step) = &pr.step {
            let _ = writeln!(out, "    step: {step:?}");
        }
        if let Some(why) = &pr.why_waiting {
            let _ = writeln!(out, "    why: {why}");
        }
        if let Some(t) = &pr.train {
            let _ = writeln!(
                out,
                "    train: seat_ahead={:?} in_candidate={} held_out={:?}",
                t.seat_ahead, t.in_candidate, t.held_out
            );
        }
        for job in &pr.jobs {
            let _ = writeln!(
                out,
                "    job {}: {} state={} alive={} waited={}s deadline_in={:?}s",
                job.job_id, job.purpose, job.state, job.alive, job.waited, job.deadline_in_secs
            );
        }
        if !pr.degraded.is_empty() {
            let _ = writeln!(out, "    degraded: {}", pr.degraded.len());
        }
        if let Some(r) = &pr.retry {
            let _ = writeln!(
                out,
                "    retry: kind={:?} in={:?}s wake_in={:?}s",
                r.kind, r.in_secs, r.mailbox_wake_in_secs
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use conary_core::policy::Class;
    use conary_github::events::store::status::{
        IndexUnavailable, LedgerSource, LedgerUnread, PrStatusDetail, SocketUnavailable,
        TrainStatus, UnifiedStatus,
    };
    use conary_github::flow::{Stage, Status};

    use super::format_human;

    fn base_status() -> UnifiedStatus {
        UnifiedStatus {
            base: Status {
                repo: "Owner/Repo".parse().unwrap(),
                read_at: Some(100),
                switches: Vec::new(),
                degraded: Vec::new(),
                prs: Vec::new(),
            },
            last_pass_at: Some(100),
            ledger_source: LedgerSource::Index,
            mailbox: None,
            train: None,
            train_unread: None,
            details: Vec::new(),
        }
    }

    fn pr_detail(pr: u64) -> PrStatusDetail {
        PrStatusDetail {
            pr,
            open: true,
            closed_at: None,
            head: None,
            stage: Some(Stage::Proof),
            step: None,
            why_waiting: None,
            wait_on: None,
            wait_until: None,
            overdue_at: None,
            class: None,
            raises: Vec::new(),
            train: None,
            ledger_unread: None,
            jobs: Vec::new(),
            degraded: Vec::new(),
            retry: None,
            last_pass_at: None,
            last_status: None,
            last_label_stage: None,
        }
    }

    #[test]
    fn human_renders_train_unread_and_pr_ledger_unread_inline() {
        let mut s = base_status();
        s.train_unread = Some(LedgerUnread::Index(IndexUnavailable::Error(
            "invalid train".into(),
        )));
        let mut pr3 = pr_detail(3);
        pr3.class = Some(Class::R2);
        pr3.raises = vec!["r2".into()];
        let mut pr4 = pr_detail(4);
        pr4.ledger_unread = Some(LedgerUnread::Index(IndexUnavailable::Error(
            "invalid author".into(),
        )));
        let pr5 = pr_detail(5);
        s.details = vec![pr3, pr4, pr5];

        let text = format_human(&s);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines[0], "Owner/Repo (last pass: 100, ledger: index)");
        assert_eq!(lines[1], "  train: unread (index error: invalid train)");
        assert_eq!(lines[2], "  #3 (open) stage=Proof class=R2 [raises: r2]");
        assert_eq!(
            lines[3],
            "  #4 (open) stage=Proof class=- [ledger unread: index error: invalid author]"
        );
        assert_eq!(lines[4], "  #5 (open) stage=Proof class=-");
    }

    #[test]
    fn human_renders_partial_train_unread_and_socket_ledger_unread() {
        let mut s = base_status();
        s.train = Some(TrainStatus {
            seated_prs: vec![3],
            in_flight: None,
            red_alone: Vec::new(),
        });
        s.train_unread = Some(LedgerUnread::Index(IndexUnavailable::Error(
            "invalid candidate".into(),
        )));
        let mut pr3 = pr_detail(3);
        pr3.class = Some(Class::R2);
        pr3.raises = vec!["r2".into()];
        pr3.ledger_unread = Some(LedgerUnread::Index(IndexUnavailable::Error(
            "invalid candidate".into(),
        )));
        let mut pr4 = pr_detail(4);
        pr4.ledger_unread = Some(LedgerUnread::Socket(SocketUnavailable::TimedOut));
        let mut pr5 = pr_detail(5);
        pr5.ledger_unread = Some(LedgerUnread::Socket(SocketUnavailable::Refused));
        let mut pr6 = pr_detail(6);
        pr6.ledger_unread = Some(LedgerUnread::Socket(SocketUnavailable::Error(
            "busy".into(),
        )));
        s.details = vec![pr3, pr4, pr5, pr6];

        let text = format_human(&s);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(
            lines[1],
            "  train: seated [#3], candidate none [unread: index error: invalid candidate]"
        );
        assert_eq!(
            lines[2],
            "  #3 (open) stage=Proof class=R2 [raises: r2] [ledger unread: index error: invalid candidate]"
        );
        assert_eq!(
            lines[3],
            "  #4 (open) stage=Proof class=- [ledger unread: socket timed out]"
        );
        assert_eq!(
            lines[4],
            "  #5 (open) stage=Proof class=- [ledger unread: socket refused]"
        );
        assert_eq!(
            lines[5],
            "  #6 (open) stage=Proof class=- [ledger unread: socket error: busy]"
        );
    }
}
