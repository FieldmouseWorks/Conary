//! Drain local workers, live statuses, pending landings, and deferred
//! dispatches when a repository is retired from `events` configuration.

use std::collections::BTreeSet;
use std::path::Path;

use conary_core::Store;
use conary_core::op::Repo;

use super::persist::{self, Result};
use super::{Config, Data, Level, Next, Report, Stage, Step, Write, deferred, jobs, ledger, pause};

/// Summary of local retirement work and whether remote calls are still needed.
pub(crate) struct Local {
    pub needs_remote: bool,
    pub needs_ledger: bool,
    pub errors: Vec<(u64, String)>,
}

/// Converts per-PR local errors into `Report`s so queue retries are scheduled.
pub(crate) fn local_reports(repo: &Repo, errors: &[(u64, String)]) -> Vec<Report> {
    errors
        .iter()
        .map(|(pr, err)| error_report(repo, *pr, err.clone()))
        .collect()
}

fn error_report(repo: &Repo, pr: u64, err: String) -> Report {
    Report {
        repo: repo.clone(),
        pr,
        next: None,
        error: Some(err),
        owner_approval: None,
        revision: None,
    }
}

/// Cancels unfinished local workers and moves any `live` permissions into
/// `cleanup` without requiring GitHub or ledger access.
pub(crate) fn local(root: &Path, repo: &Repo) -> Result<Local> {
    let data = Data::open(root, repo)?;
    let mut out = Local {
        needs_remote: false,
        needs_ledger: false,
        errors: Vec::new(),
    };
    for pr in data.records()? {
        let mut record = match data.load(pr) {
            Ok(record) => record,
            Err(e) => {
                out.errors.push((pr, e.to_string()));
                continue;
            }
        };
        let paused = pause::read(root, repo)
            .ok()
            .flatten()
            .is_some_and(|p| p.covers(pr));
        let why = if paused {
            pause::Stop::Paused
        } else {
            pause::Stop::Obsolete
        };
        let cancelled: Result<()> = (|| {
            let mut changed = false;
            for work in &record.jobs {
                let answer: jobs::Completion = persist::load(&work.path.with_extension("answer"))?;
                if answer.result.is_none() {
                    jobs::cancel(work, why)?;
                    changed |= record.memory.stopping.insert(work.job.id.clone());
                }
            }
            if changed {
                data.save(pr, &record)?;
            }
            Ok(())
        })();
        // Always demote live permissions into cleanup even if worker cancellation failed.
        let withdrawn = ledger::withdraw_live(pr, &data, &mut record);
        out.needs_remote |= !record.cleanup.is_empty()
            || record.landing.is_some()
            || !record.pending.is_empty()
            || !record.dispatches.is_empty();
        out.needs_ledger |= record.landing.is_some() || !record.pending.is_empty();
        if let Err(e) = cancelled.and(withdrawn) {
            out.errors.push((pr, e.to_string()));
        }
    }
    Ok(out)
}

/// Drains remaining remote state (`landing`/`pending` reconciliation, status
/// revocation in `cleanup`, and deferred dispatches) for a retired repository.
pub(crate) fn remote<G: Write>(
    root: &Path,
    repo: &Repo,
    config: &Config,
    github: &G,
    mut store: Option<&mut Store>,
    now: u64,
    local_errors: &[(u64, String)],
) -> Result<Vec<Report>> {
    let data = Data::open(root, repo)?;
    let mut reports = Vec::new();
    let mut visited = BTreeSet::new();
    for pr in data.records()? {
        visited.insert(pr);
        let local_err = local_errors
            .iter()
            .find(|(p, _)| *p == pr)
            .map(|(_, e)| e.as_str());
        let mut record = match data.load(pr) {
            Ok(record) => record,
            Err(e) => {
                reports.push(error_report(
                    repo,
                    pr,
                    join_errors(local_err, Some(&e.to_string())),
                ));
                continue;
            }
        };
        let reconciled = if record.landing.is_some() || !record.pending.is_empty() {
            match store.as_deref_mut() {
                Some(store) => ledger::reconcile(
                    &config.settings,
                    github,
                    repo,
                    &data,
                    store,
                    pr,
                    &mut record,
                ),
                None => Err("pending landing needs an anchored ledger".into()),
            }
        } else {
            Ok(())
        };
        let withdrawn = ledger::withdraw_live(pr, &data, &mut record);
        let cleaned = ledger::cleanup(
            github,
            repo,
            pr,
            &data,
            &mut record,
            &config.settings.flow_authors,
        );
        let abandoned = if record.dispatches.is_empty() {
            Ok(())
        } else {
            deferred::abandon(
                github,
                &repo.to_string(),
                pr,
                &mut record,
                &data,
                &config.settings.deferred,
                now,
            )
        };
        if let Some(limit) = github.limited() {
            return Err(limit.into());
        }
        let remote_err = reconciled
            .and(withdrawn)
            .and(cleaned)
            .and(abandoned)
            .err()
            .map(|e| e.to_string());
        if local_err.is_some() || remote_err.is_some() {
            reports.push(error_report(
                repo,
                pr,
                join_errors(local_err, remote_err.as_deref()),
            ));
            continue;
        }
        let deferred_wait = deferred::next_stop_check(&record, &config.settings.deferred, now);
        let pending_wait = record
            .landing
            .iter()
            .chain(&record.pending)
            .any(|l| l.permission.is_some())
            .then(|| now.saturating_add(60));
        if let Some(at) = [deferred_wait, pending_wait].into_iter().flatten().min() {
            reports.push(Report {
                repo: repo.clone(),
                pr,
                next: Some(Next {
                    stage: Stage::None,
                    step: Step::Wait { until: Some(at) },
                    description: "Draining retired repository".into(),
                    wait_until: Some(at),
                    overdue_at: None,
                    queued: None,
                    proof: None,
                    deadline: None,
                    wait_on: None,
                    on_usage: false,
                    owner_notice: None,
                    switches: Vec::new(),
                    priority: Level::default(),
                    degraded: Vec::new(),
                    recovery: None,
                    owner: None,
                }),
                error: None,
                owner_approval: None,
                revision: None,
            });
        }
    }
    for (pr, err) in local_errors {
        if !visited.contains(pr) {
            reports.push(error_report(repo, *pr, err.clone()));
        }
    }
    Ok(reports)
}

fn join_errors(local: Option<&str>, remote: Option<&str>) -> String {
    match (local, remote) {
        (Some(l), Some(r)) => format!("{l}; {r}"),
        (Some(l), None) => l.to_owned(),
        (None, Some(r)) => r.to_owned(),
        (None, None) => String::new(),
    }
}
