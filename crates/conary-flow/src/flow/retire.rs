//! Drain local workers, live statuses, pending landings, and deferred
//! dispatches when a repository is retired from `events` configuration.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::Path;

use conary_core::Store;
use conary_core::op::Repo;
use serde::{Deserialize, Serialize};

use super::persist::{self, Result};
use super::{Data, Level, Next, Report, Stage, Step, Write, deferred, jobs, ledger, pause};

const SETTINGS_FILE: &str = "retire.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum SavedAccount {
    Account(crate::account::Account),
    LegacyLogin(String),
}

/// Accounts remembered for retirement: typed `{login, id}` entries plus any
/// legacy bare-login strings kept only as fallback markers and never matched.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SavedAccounts {
    pub accounts: crate::account::Accounts,
    legacy: BTreeSet<String>,
}

impl SavedAccounts {
    pub(crate) fn from_accounts(accounts: crate::account::Accounts) -> Self {
        Self {
            accounts,
            legacy: BTreeSet::new(),
        }
    }

    pub(crate) fn has_legacy(&self) -> bool {
        !self.legacy.is_empty()
    }
}

impl Serialize for SavedAccounts {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        if self.legacy.is_empty() {
            return self.accounts.serialize(serializer);
        }
        let items: Vec<SavedAccount> = self
            .accounts
            .iter()
            .cloned()
            .map(SavedAccount::Account)
            .chain(self.legacy.iter().cloned().map(SavedAccount::LegacyLogin))
            .collect();
        items.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SavedAccounts {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let items = Vec::<SavedAccount>::deserialize(deserializer)?;
        let mut accounts = crate::account::Accounts::default();
        let mut legacy = BTreeSet::new();
        for item in items {
            match item {
                SavedAccount::Account(account) => {
                    accounts.insert(account);
                }
                SavedAccount::LegacyLogin(login) => {
                    legacy.insert(login);
                }
            }
        }
        Ok(Self { accounts, legacy })
    }
}

/// Non-secret repository flow settings remembered across live passes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct FlowSettings {
    pub flow_authors: SavedAccounts,
    pub review_authors: SavedAccounts,
    pub review_adapter: super::ReviewAdapter,
    pub deferred: super::DeferredConfig,
}

impl FlowSettings {
    pub(crate) fn from_flow(settings: &super::Settings) -> Self {
        Self {
            flow_authors: SavedAccounts::from_accounts(settings.flow_authors.clone()),
            review_authors: SavedAccounts::from_accounts(settings.review_authors.clone()),
            review_adapter: settings.review_adapter.clone(),
            deferred: settings.deferred.clone(),
        }
    }

    pub(crate) fn into_flow(self) -> super::Settings {
        super::Settings {
            flow_authors: self.flow_authors.accounts,
            review_authors: self.review_authors.accounts,
            review_adapter: self.review_adapter,
            deferred: self.deferred,
            ..super::Settings::default()
        }
    }
}

/// Non-secret repository state remembered across live passes so removing a
/// repo from `FlowConfig::Each` or clearing `anchor_repo` in `events` config
/// can still reconcile pending landings and clean up statuses and deferred runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Remembered {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flow: Option<FlowSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_repo: Option<String>,
}

fn read_existing(path: &Path) -> Result<Option<Remembered>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice::<Remembered>(&bytes).ok()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Persists the repository's non-secret retirement settings beside its flow
/// records when they have not been saved yet or have changed.
pub(crate) fn remember(data: &Data, settings: &super::Settings) -> Result<()> {
    let path = data.dir().join(SETTINGS_FILE);
    let existing = read_existing(&path)?;
    let snapshot = Remembered {
        flow: Some(FlowSettings::from_flow(settings)),
        anchor_repo: existing.as_ref().and_then(|s| s.anchor_repo.clone()),
    };
    if existing.as_ref() == Some(&snapshot) {
        return Ok(());
    }
    persist::save(&path, &snapshot)
}

/// Persists the ledger's anchor repository beside `repo`'s flow records when it
/// has not been saved yet or has changed, preserving any remembered settings.
pub fn remember_anchor(root: &Path, repo: &Repo, anchor_repo: &str) -> Result<()> {
    let data = Data::open(root, repo)?;
    let path = data.dir().join(SETTINGS_FILE);
    let existing = read_existing(&path)?;
    let snapshot = Remembered {
        flow: existing.as_ref().and_then(|s| s.flow.clone()),
        anchor_repo: Some(anchor_repo.to_owned()),
    };
    if existing.as_ref() == Some(&snapshot) {
        return Ok(());
    }
    persist::save(&path, &snapshot)
}

/// Loads previously remembered non-secret retirement state for `repo`, if any
/// live pass recorded it.
pub(crate) fn remembered(root: &Path, repo: &Repo) -> Result<Option<Remembered>> {
    let path = persist::dir(root, repo).join(SETTINGS_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Summary of local retirement work and whether remote calls are still needed.
pub(crate) struct Local {
    pub needs_remote: bool,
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
                if !jobs::has_answer(work)? {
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
        if let Err(e) = cancelled.and(withdrawn) {
            out.errors.push((pr, e.to_string()));
        }
    }
    Ok(out)
}

pub(crate) type StoreHook<'a> = &'a mut dyn FnMut(&mut dyn FnMut(&mut Store)) -> Result<()>;

/// Drains remaining remote state (`landing`/`pending` reconciliation, status
/// revocation in `cleanup`, and deferred dispatches) for a retired repository.
/// `with_store` acquires, publishes, and releases the anchored ledger on
/// demand only around each PR's `landing`/`pending` reconciliation so status
/// cleanup and deferred cancellation never hold the writer lock.
pub(crate) fn remote<G: Write>(
    root: &Path,
    repo: &Repo,
    settings: &super::Settings,
    github: &G,
    mut with_store: Option<StoreHook<'_>>,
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
            match with_store.as_deref_mut() {
                Some(with_store) => {
                    let mut outcome = Ok(());
                    with_store(&mut |store| {
                        outcome = ledger::reconcile(
                            settings,
                            github,
                            repo,
                            &data,
                            store,
                            pr,
                            &mut record,
                        );
                    })?;
                    outcome
                }
                None => Err("pending landing needs an anchored ledger".into()),
            }
        } else {
            Ok(())
        };
        let withdrawn = ledger::withdraw_live(pr, &data, &mut record);
        let cleaned = ledger::cleanup(github, repo, pr, &data, &mut record, &settings.flow_authors);
        let abandoned = if record.dispatches.is_empty() {
            Ok(())
        } else {
            deferred::abandon(
                github,
                &repo.to_string(),
                pr,
                &mut record,
                &data,
                &settings.deferred,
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
        let deferred_wait = deferred::next_stop_check(&record, &settings.deferred, now);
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
