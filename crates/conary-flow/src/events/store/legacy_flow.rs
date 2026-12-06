//! Legacy v2 per-PR record (`flow/<owner>/<repo>/<pr>.json`, `open`) and job
//! sidecar (`.job`, `.answer`, `.cancel`, `.wait`, `.log`) discovery,
//! crash-safe import into `flow.db`, and lossless export for `N-1` rollback.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::jobs::{self, NewJob};
use super::legacy::{Moved, aside, check, digest_key};
use super::records;
use super::{FlowDbError, Result};
use crate::flow::jobs::{Completion, Invocation, Wait};
use crate::flow::{Record, persist, switches};

/// Kind of legacy file under `data/flow/<owner>/<repo>/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FileKind {
    Open,
    Record(u64),
    Job(u64, u64),
    Answer(u64, u64),
    Cancel(u64, u64),
    Wait(u64, u64),
    Log(u64, u64),
}

/// One discovered legacy file under `data/flow/<owner>/<repo>/`.
#[derive(Debug, Clone)]
struct Discovered {
    repo: String,
    dir: PathBuf,
    base_name: String,
    rel: String,
    kind: FileKind,
}

fn parse_pr_seq(stem: &str) -> Option<(u64, u64)> {
    let (pr, seq) = stem.split_once('-')?;
    Some((pr.parse().ok()?, seq.parse().ok()?))
}

fn classify_base_name(name: &str) -> Option<FileKind> {
    if name == "open" {
        return Some(FileKind::Open);
    }
    let (stem, ext) = name.rsplit_once('.')?;
    match ext {
        "json" => stem.parse::<u64>().ok().map(FileKind::Record),
        "job" => parse_pr_seq(stem).map(|(p, s)| FileKind::Job(p, s)),
        "answer" => parse_pr_seq(stem).map(|(p, s)| FileKind::Answer(p, s)),
        "cancel" => parse_pr_seq(stem).map(|(p, s)| FileKind::Cancel(p, s)),
        "wait" => parse_pr_seq(stem).map(|(p, s)| FileKind::Wait(p, s)),
        "log" => parse_pr_seq(stem).map(|(p, s)| FileKind::Log(p, s)),
        _ => None,
    }
}

/// Validates an intermediate directory entry under `data/flow/`:
/// - returns `Ok(true)` if `path` is a real directory owned by `euid`,
/// - returns `Ok(false)` if `path` is a regular file (e.g. `machine.pause`,
///   `mailbox.nudge`, `.tmp*`),
/// - refuses symlinks, special files (FIFOs/sockets/devices), and foreign-owned
///   directories with `FlowDbError::Refused`.
fn check_tree_entry(path: &Path, euid: u32) -> Result<bool> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(FlowDbError::Refused(format!(
            "{} must not be a symlink",
            path.display()
        )));
    }
    if meta.is_dir() {
        if meta.uid() != euid {
            return Err(FlowDbError::Refused(format!(
                "{} is owned by uid {}, not this one ({euid})",
                path.display(),
                meta.uid()
            )));
        }
        return Ok(true);
    }
    if meta.file_type().is_file() {
        return Ok(false);
    }
    Err(FlowDbError::Refused(format!(
        "{} must be a directory or regular file",
        path.display()
    )))
}

/// Validates `<data>/flow` via `symlink_metadata`. Returns `Ok(true)` if it
/// exists as a real directory owned by the current user, `Ok(false)` if absent,
/// and `Err(FlowDbError::Refused)` if it is a symlink, non-directory, or
/// owned by another UID.
pub(crate) fn check_flow_root(data: &Path) -> Result<bool> {
    let euid = conary_core::private::euid();
    let flow_root = data.join("flow");
    match fs::symlink_metadata(&flow_root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Ok(m) if m.file_type().is_symlink() => Err(FlowDbError::Refused(format!(
            "{} must be a directory, not a symlink",
            flow_root.display()
        ))),
        Ok(m) if !m.is_dir() => Err(FlowDbError::Refused(format!(
            "{} must be a directory",
            flow_root.display()
        ))),
        Ok(m) if m.uid() != euid => Err(FlowDbError::Refused(format!(
            "{} is owned by uid {}, not this one ({euid})",
            flow_root.display(),
            m.uid()
        ))),
        Ok(_) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/// Discovers legacy flow files under `data/flow/<owner>/<repo>/`, deduplicating
/// `<base>` and `<base>.importing` pairs. Refuses symlinks, special entries,
/// and foreign-owned directories/legacy files loudly rather than skipping them.
fn discover(data: &Path) -> Result<Vec<Discovered>> {
    if !check_flow_root(data)? {
        return Ok(Vec::new());
    }
    let euid = conary_core::private::euid();
    let flow_root = data.join("flow");
    let owners = fs::read_dir(&flow_root)?;

    let mut found: BTreeMap<(String, String), Discovered> = BTreeMap::new();
    for owner_entry in owners {
        let owner_entry = owner_entry?;
        let owner_path = owner_entry.path();
        if !check_tree_entry(&owner_path, euid)? {
            continue;
        }
        let Some(owner) = owner_entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        for repo_entry in fs::read_dir(&owner_path)? {
            let repo_entry = repo_entry?;
            let repo_path = repo_entry.path();
            if !check_tree_entry(&repo_path, euid)? {
                continue;
            }
            let Some(name) = repo_entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let repo = format!("{owner}/{name}").to_lowercase();
            for entry in fs::read_dir(&repo_path)? {
                let entry = entry?;
                let Some(fname) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let base_name = fname
                    .strip_suffix(".importing")
                    .map(str::to_owned)
                    .unwrap_or(fname);
                let Some(kind) = classify_base_name(&base_name) else {
                    continue;
                };
                check(&entry.path())?;
                let rel = format!("flow/{repo}/{base_name}");
                found
                    .entry((repo.clone(), base_name.clone()))
                    .or_insert_with(|| Discovered {
                        repo: repo.clone(),
                        dir: repo_path.clone(),
                        base_name,
                        rel,
                        kind,
                    });
            }
        }
    }
    Ok(found.into_values().collect())
}

/// Relative paths of legacy flow record/job files waiting in `data/flow/` to be
/// imported at the next open. Propagates refusals on symlinks, special files,
/// or foreign-owned directories/files instead of swallowing them.
pub(crate) fn waiting(data: &Path) -> Result<Vec<String>> {
    let items = discover(data)?;
    let mut out = Vec::new();
    for item in items {
        let live = item.dir.join(&item.base_name);
        let importing = item.dir.join(format!("{}.importing", item.base_name));
        if check(&live)? {
            out.push(item.rel.clone());
        }
        if check(&importing)? {
            out.push(format!("{}.importing", item.rel));
        }
    }
    Ok(out)
}

/// Validates and decodes legacy `.cancel` marker bytes into `jobs.cancel_reason`.
fn parse_cancel_marker(bytes: &[u8], path: &Path) -> Result<&'static str> {
    match bytes {
        b"obsolete\n" => Ok("obsolete"),
        b"paused\n" => Ok("paused"),
        b"held\n" => Ok("held"),
        b"deadline\n" => Ok("deadline"),
        _ => Err(FlowDbError::Refused(format!(
            "{} doesn't read as a valid cancel marker, so it isn't imported and conaryd doesn't start",
            path.display()
        ))),
    }
}

struct StagedFile {
    item: Discovered,
    live: PathBuf,
    bytes: Vec<u8>,
    digest: String,
    already_imported: bool,
}

#[derive(Default)]
struct JobBundle {
    invocation: Option<(Invocation, String)>,
    completion: Option<(Completion, String)>,
    cancel: Option<&'static str>,
    wait: Option<Wait>,
    log_tail: Option<String>,
    any_fresh: bool,
    source_path: PathBuf,
}

/// Imports every legacy PR record and job sidecar under `data/flow/` inside the
/// caller's `IMMEDIATE` transaction, tracking renames in `moved` and `staged`
/// so any error rolls back all DB changes and restores every file untouched.
pub(super) fn import_in(
    data: &Path,
    tx: &Connection,
    moved: &mut Vec<Moved>,
    staged: &mut Vec<(PathBuf, PathBuf)>,
    touched_dirs: &mut BTreeSet<PathBuf>,
    now: u64,
) -> Result<Option<String>> {
    super::legacy::refuse_if_exporting(data)?;
    let discovered = discover(data)?;
    if discovered.is_empty() {
        return Ok(None);
    }

    let mut files = Vec::with_capacity(discovered.len());
    for item in discovered {
        let live = item.dir.join(&item.base_name);
        let importing = item.dir.join(format!("{}.importing", item.base_name));
        let migrated = item.dir.join(format!("{}.migrated", item.base_name));
        if check(&live)? {
            if check(&importing)? {
                aside(&importing, &migrated)?;
            }
            fs::rename(&live, &importing)?;
            moved.push(Moved {
                from: live.clone(),
                to: importing.clone(),
            });
            touched_dirs.insert(item.dir.clone());
        }
        if !check(&importing)? {
            continue;
        }
        let bytes = fs::read(&importing)?;
        let digest = crate::attest::hex(&Sha256::digest(&bytes));
        let key = digest_key(&item.rel);
        let imported: Option<String> = tx
            .query_row(
                "SELECT value FROM schema_meta WHERE key = ?1",
                [&key],
                |r| r.get(0),
            )
            .optional()?;
        let already_imported = imported.as_deref() == Some(digest.as_str());
        touched_dirs.insert(item.dir.clone());
        staged.push((importing, migrated));
        files.push(StagedFile {
            item,
            live,
            bytes,
            digest,
            already_imported,
        });
    }

    // Group fresh files by repo for coherent open-set + job-to-record matching.
    let mut open_files: BTreeMap<String, switches::Open> = BTreeMap::new();
    let mut pr_records: BTreeMap<(String, u64), Record> = BTreeMap::new();
    let mut job_bundles: BTreeMap<(String, u64, u64), JobBundle> = BTreeMap::new();
    let mut digest_updates: Vec<(String, String)> = Vec::new();

    for f in &files {
        if f.already_imported {
            continue;
        }
        let bad = |e: serde_json::Error| {
            FlowDbError::Refused(format!(
                "{} doesn't read, so it isn't imported and conaryd doesn't start: {e}",
                f.live.display()
            ))
        };
        match f.item.kind {
            FileKind::Open => {
                let open: switches::Open = serde_json::from_slice(&f.bytes).map_err(bad)?;
                open_files.insert(f.item.repo.clone(), open);
            }
            FileKind::Record(pr) => {
                let mut record: Record = serde_json::from_slice(&f.bytes).map_err(bad)?;
                record.recover_capacity();
                pr_records.insert((f.item.repo.clone(), pr), record);
            }
            FileKind::Job(pr, seq) => {
                let inv: Invocation = serde_json::from_slice(&f.bytes).map_err(bad)?;
                let raw = serde_json::to_string(&inv).map_err(|e| {
                    FlowDbError::Refused(format!("invocation doesn't serialize: {e}"))
                })?;
                let bundle = job_bundles
                    .entry((f.item.repo.clone(), pr, seq))
                    .or_default();
                bundle.invocation = Some((inv, raw));
                bundle.any_fresh = true;
                bundle.source_path = f.live.clone();
            }
            FileKind::Answer(pr, seq) => {
                let comp: Completion = serde_json::from_slice(&f.bytes).map_err(bad)?;
                let raw = serde_json::to_string(&comp).map_err(|e| {
                    FlowDbError::Refused(format!("completion doesn't serialize: {e}"))
                })?;
                let bundle = job_bundles
                    .entry((f.item.repo.clone(), pr, seq))
                    .or_default();
                bundle.completion = Some((comp, raw));
                bundle.any_fresh = true;
                bundle.source_path = f.live.clone();
            }
            FileKind::Cancel(pr, seq) => {
                let reason = parse_cancel_marker(&f.bytes, &f.live)?;
                let bundle = job_bundles
                    .entry((f.item.repo.clone(), pr, seq))
                    .or_default();
                bundle.cancel = Some(reason);
                bundle.any_fresh = true;
                bundle.source_path = f.live.clone();
            }
            FileKind::Wait(pr, seq) => {
                let wait: Wait = serde_json::from_slice(&f.bytes).map_err(bad)?;
                let bundle = job_bundles
                    .entry((f.item.repo.clone(), pr, seq))
                    .or_default();
                bundle.wait = Some(wait);
                bundle.any_fresh = true;
                bundle.source_path = f.live.clone();
            }
            FileKind::Log(pr, seq) => {
                let tail = jobs::cap_log_tail(&f.bytes);
                let bundle = job_bundles
                    .entry((f.item.repo.clone(), pr, seq))
                    .or_default();
                if !tail.is_empty() {
                    bundle.log_tail = Some(tail);
                }
                bundle.any_fresh = true;
                bundle.source_path = f.live.clone();
            }
        }
        digest_updates.push((digest_key(&f.item.rel), f.digest.clone()));
    }

    if digest_updates.is_empty() {
        return Ok(None);
    }

    for (repo, open) in &open_files {
        records::set_repo_last_pass_at(tx, repo, open.at)?;
    }

    let mut imported_records = 0usize;
    for ((repo, pr), record) in &pr_records {
        let has_unfinished_job = job_bundles.iter().any(|((r, p, _), b)| {
            r == repo && p == pr && b.invocation.is_some() && b.completion.is_none()
        });
        let has_work = !record.is_clean() || has_unfinished_job;
        let (open, closed_at, last_pass_at) = match open_files.get(repo) {
            Some(o) => {
                if o.prs.contains(pr) || has_work {
                    (true, None, Some(o.at))
                } else {
                    (false, Some(o.at), Some(o.at))
                }
            }
            None => (true, None, None),
        };
        records::upsert_imported(tx, repo, *pr, open, closed_at, last_pass_at, record, now)?;
        imported_records += 1;
    }

    let mut imported_jobs = 0usize;
    for ((repo, pr, seq), bundle) in job_bundles {
        if !bundle.any_fresh {
            continue;
        }
        let existing = jobs::load(tx, &repo, pr, seq)?;
        let record_work = pr_records
            .get(&(repo.clone(), pr))
            .cloned()
            .or_else(|| records::load(tx, &repo, pr).ok().flatten())
            .and_then(|r| {
                let id = format!("{pr}-{seq}");
                r.jobs.into_iter().find(|w| w.job.id == id)
            });

        let (inv, request_json) = match bundle.invocation {
            Some(pair) => pair,
            None => match &existing {
                Some(row) => {
                    let inv: Invocation = serde_json::from_str(&row.request_json).map_err(|e| {
                        FlowDbError::Refused(format!(
                            "existing job {repo}#{pr}-{seq} request doesn't read: {e}"
                        ))
                    })?;
                    (inv, row.request_json.clone())
                }
                None => {
                    return Err(FlowDbError::Refused(format!(
                        "{} has no matching .job invocation, so it isn't imported",
                        bundle.source_path.display()
                    )));
                }
            },
        };

        let purpose = record_work
            .as_ref()
            .map(|w| jobs::purpose_str(&w.purpose))
            .or_else(|| existing.as_ref().map(|e| e.summary.purpose.as_str()))
            .unwrap_or_else(|| jobs::purpose_from_task(&inv.task));
        let started_at = record_work
            .as_ref()
            .map(|w| w.job.started)
            .or_else(|| existing.as_ref().map(|e| e.summary.started_at))
            .unwrap_or(0);
        let deadline = record_work
            .as_ref()
            .map(|w| w.deadline)
            .unwrap_or(inv.deadline);
        let wait_cap = record_work
            .as_ref()
            .and_then(|w| w.wait_cap)
            .or(inv.wait_cap);
        let posted = record_work
            .as_ref()
            .map(|w| w.posted)
            .or_else(|| existing.as_ref().map(|e| e.summary.posted))
            .unwrap_or(false);
        let cancel_reason = bundle.cancel.map(str::to_owned).or_else(|| {
            existing
                .as_ref()
                .and_then(|e| e.summary.cancel_reason.clone())
        });
        let (completion, answer_json) = match bundle.completion {
            Some((c, raw)) => (Some(c), Some(raw)),
            None => match existing.as_ref().and_then(|e| e.answer_json.clone()) {
                Some(raw) => {
                    let c: Completion = serde_json::from_str(&raw).map_err(|e| {
                        FlowDbError::Refused(format!(
                            "existing job {repo}#{pr}-{seq} answer doesn't read: {e}"
                        ))
                    })?;
                    (Some(c), Some(raw))
                }
                None => (None, None),
            },
        };
        let (waited, waiting_since) = match (&bundle.wait, &completion) {
            (Some(w), Some(c)) if c.result.is_some() => (w.waited.max(c.waited), None),
            (Some(w), _) => (w.waited, w.waiting_since),
            (None, Some(c)) if c.result.is_some() => (c.waited, None),
            (None, _) => existing
                .as_ref()
                .map(|e| (e.summary.waited, e.summary.waiting_since))
                .unwrap_or((0, None)),
        };
        let (state, ended_at) = match &completion {
            Some(c) if c.result.is_some() => {
                let st = if cancel_reason.as_deref().is_some_and(|r| r != "deadline") {
                    "cancelled"
                } else if matches!(c.result, Some(Ok(_))) {
                    "done"
                } else if cancel_reason.as_deref() == Some("deadline")
                    || c.at >= deadline.saturating_add(c.waited)
                {
                    "timed_out"
                } else {
                    "failed"
                };
                (st, Some(c.at))
            }
            _ => ("running", None),
        };

        jobs::upsert(
            tx,
            &NewJob {
                repo: &repo,
                pr,
                seq,
                purpose,
                state,
                started_at,
                ended_at,
                deadline,
                wait_cap,
                waited,
                waiting_since,
                posted,
                request_json: &request_json,
                answer_json: answer_json.as_deref(),
                cancel_reason: cancel_reason.as_deref(),
                log_tail: bundle.log_tail.as_deref(),
                updated_at: now,
            },
        )?;
        imported_jobs += 1;
    }

    // Reconcile any previously-open PRs that a fresh legacy `open` file now
    // omits (e.g. closed during rollback before returning to v2), as long as
    // they have no active jobs or pending cleanup/landing work.
    for (repo, open) in &open_files {
        for pr in records::open_prs(tx, repo, None)? {
            if open.prs.contains(&pr) {
                continue;
            }
            let has_active_job = jobs::has_active_for_pr(tx, repo, pr)?;
            let has_work = records::load(tx, repo, pr)?.is_some_and(|r| {
                !r.live.is_empty()
                    || !r.cleanup.is_empty()
                    || r.landing.is_some()
                    || !r.pending.is_empty()
                    || !r.dispatches.is_empty()
            });
            if !has_active_job && !has_work {
                records::mark_closed(tx, repo, pr, open.at, now)?;
            }
        }
    }

    for (key, digest) in digest_updates {
        tx.execute(
            "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, digest],
        )?;
    }

    Ok(Some(format!(
        "flow: {imported_records} PR records, {imported_jobs} jobs"
    )))
}

/// Writes raw bytes atomically to `path` via `persist::temporary` + persist +
/// parent dir fsync, appending a trailing newline if absent.
fn write_raw(path: &Path, bytes: &[u8]) -> Result<()> {
    write_bytes(path, bytes, true)
}

/// Writes exact bytes atomically to `path` without altering trailing newlines.
pub(super) fn write_exact(path: &Path, bytes: &[u8]) -> Result<()> {
    write_bytes(path, bytes, false)
}

/// Validates pre-existing legacy flow files before `export` writes `.exporting`
/// or modifies live files.
pub(super) fn precheck_export(data: &Path, force: bool) -> Result<()> {
    if !force {
        check_flow_root(data)?;
        return Ok(());
    }
    for item in discover(data)? {
        check(&item.dir.join(&item.base_name))?;
        check(&item.dir.join(format!("{}.importing", item.base_name)))?;
    }
    Ok(())
}

fn write_bytes(path: &Path, bytes: &[u8], ensure_newline: bool) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| FlowDbError::Refused("export path has no parent".into()))?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let mut temp = persist::temporary(parent)?;
    temp.write_all(bytes)?;
    if ensure_newline && !bytes.ends_with(b"\n") {
        temp.write_all(b"\n")?;
    }
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| FlowDbError::Io(e.error))?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// Exports active/open PR records (`<owner>/<repo>/<pr>.json`, `open`) and
/// active job sidecars (`.job`, `.answer`, `.cancel`, `.wait`, `.log`) from
/// `flow.db` so a rollback to `N-1` works losslessly.
///
/// Under `force`, any pre-existing legacy flow files (`open`, `<pr>.json`,
/// `.job`, `.answer`, `.cancel`, `.wait`, `.log`, and `.importing` variants)
/// not in the newly exported set are removed, and any repo that previously had
/// legacy files but now has zero open PRs gets an empty `open` set so neither
/// `N-1` nor a later import can resurrect closed PRs or stale jobs. Guarded
/// files (`pause`, `machine.pause`, `*.migrated*`, `events.lock`, `*.running`,
/// `mailbox.nudge`) are never touched.
pub(crate) fn export_in(
    data: &Path,
    tx: &Connection,
    now: u64,
    force: bool,
) -> Result<(usize, usize)> {
    let pre_existing = if force { discover(data)? } else { Vec::new() };
    // Refuse symlinks or foreign-owned legacy files before modifying disk.
    for item in &pre_existing {
        check(&item.dir.join(&item.base_name))?;
        check(&item.dir.join(format!("{}.importing", item.base_name)))?;
    }

    let mut written: BTreeSet<PathBuf> = BTreeSet::new();
    let open_records = records::load_all_open(tx)?;
    let mut by_repo: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
    for (repo, pr, record_json) in &open_records {
        let path = data.join("flow").join(repo).join(format!("{pr}.json"));
        write_raw(&path, record_json.as_bytes())?;
        written.insert(path);
        by_repo.entry(repo.clone()).or_default().insert(*pr);
    }
    for item in &pre_existing {
        by_repo.entry(item.repo.clone()).or_default();
    }
    for (repo, prs) in &by_repo {
        let dir = data.join("flow").join(repo);
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        let at = records::repo_last_pass_at(tx, repo)?.unwrap_or(now);
        let open = switches::Open {
            at,
            prs: prs.clone(),
        };
        let path = dir.join("open");
        persist::save(&path, &open).map_err(|e| FlowDbError::Io(io::Error::other(e)))?;
        written.insert(path);
    }

    let export_jobs = jobs::load_exportable(tx)?;
    for job in &export_jobs {
        let dir = data.join("flow").join(&job.summary.repo);
        let stem = format!("{}-{}", job.summary.pr, job.summary.seq);
        let job_path = dir.join(format!("{stem}.job"));
        write_raw(&job_path, job.request_json.as_bytes())?;
        written.insert(job_path);
        if let Some(answer_json) = &job.answer_json {
            let answer_path = dir.join(format!("{stem}.answer"));
            write_raw(&answer_path, answer_json.as_bytes())?;
            written.insert(answer_path);
        }
        if let Some(reason) = &job.summary.cancel_reason {
            let cancel_path = dir.join(format!("{stem}.cancel"));
            write_raw(&cancel_path, jobs::legacy_cancel_marker(reason))?;
            written.insert(cancel_path);
        }
        if job.summary.waited > 0 || job.summary.waiting_since.is_some() {
            let wait = Wait {
                waited: job.summary.waited,
                waiting_since: job.summary.waiting_since,
            };
            let wait_path = dir.join(format!("{stem}.wait"));
            persist::save(&wait_path, &wait).map_err(|e| FlowDbError::Io(io::Error::other(e)))?;
            written.insert(wait_path);
        }
        if let Some(log_tail) = job.log_tail.as_deref().filter(|t| !t.is_empty()) {
            let log_path = dir.join(format!("{stem}.log"));
            write_exact(&log_path, log_tail.as_bytes())?;
            written.insert(log_path);
        }
    }

    if force {
        let mut dirs_to_sync: BTreeSet<PathBuf> = BTreeSet::new();
        for item in &pre_existing {
            for candidate in [
                item.dir.join(&item.base_name),
                item.dir.join(format!("{}.importing", item.base_name)),
            ] {
                if written.contains(&candidate) {
                    continue;
                }
                match fs::remove_file(&candidate) {
                    Ok(()) => {
                        dirs_to_sync.insert(item.dir.clone());
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        for dir in &dirs_to_sync {
            fs::File::open(dir)?.sync_all()?;
        }
    }

    Ok((open_records.len(), export_jobs.len()))
}
