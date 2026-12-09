//! What came before `flow.db`: a conaryd before it kept its mailbox in
//! `events.json` and its deliveries in `deliveries.json`, beside it in the
//! data directory, each written whole at every change.
//!
//! **Import.** As the database is opened to be used ([`import`]), each of
//! them there is imported, replacing what the database held of it: one
//! there is always the newest, since nothing of this build writes them but
//! `cn flow export-legacy`, which hands the mailbox to a conaryd from
//! before. It's done in one `IMMEDIATE` transaction, so concurrent openers
//! import it once, and each file is first renamed to `<name>.importing`,
//! so one a conaryd from before writes meanwhile is a new file, imported
//! at the next open, never renamed away unread. Its digest is kept in
//! `schema_meta`, so a `.importing` an open stopped after its commit left
//! is known for imported. Once committed it's renamed `<name>.migrated`
//! (`.migrated.1` and on, when that's taken), under the write lock again,
//! so no importer finds a file another is moving: nothing is removed. A file
//! that doesn't read fails the open, put back as it was.
//!
//! **Export.** `cn flow export-legacy` writes both files back from the
//! database, in the shape a conaryd from before reads, every field of it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::admin::{self, Why};
use super::deliveries::LIFETIME;
use super::legacy_flow;
use super::mailbox::{self, OWNED_LIFETIME, Recovery, State};
use super::{FlowDbError, Result, WorkerLock, int};
use crate::flow::{Pause, persist};

/// The mailbox's file.
pub const EVENTS: &str = "events.json";

/// The deliveries' file.
pub const DELIVERIES: &str = "deliveries.json";

/// Marker written and fsynced before any legacy export modifies live files,
/// and removed only after every exported file, stale cleanup, and audit commit
/// has succeeded and synced. Its presence indicates an interrupted export.
pub(super) const EXPORTING: &str = "flow/.exporting";

fn exporting_path(data: &Path) -> PathBuf {
    data.join("flow").join(".exporting")
}

/// Refuses loudly if an incomplete legacy export marker (`flow/.exporting`)
/// exists (or if `<data>/flow` or `.exporting` is a symlink/foreign-owned).
pub(super) fn refuse_if_exporting(data: &Path) -> Result<()> {
    if !legacy_flow::check_flow_root(data)? {
        return Ok(());
    }
    let marker = exporting_path(data);
    if check(&marker)? {
        return Err(FlowDbError::Refused(format!(
            "incomplete legacy export marker {} is present: re-run `cn flow export-legacy --force` \
             to complete it before starting conaryd or mutating flow.db",
            marker.display()
        )));
    }
    Ok(())
}

/// The mailbox as a conaryd before `flow.db` kept it in `events.json`:
/// its fields, names, defaults and order exactly as that conaryd reads and
/// writes them. A field it doesn't know (an older conaryd's `active`) is
/// read as nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyMailbox {
    pub pending: BTreeSet<String>,
    #[serde(default)]
    pub running: BTreeSet<String>,
    #[serde(default)]
    pub status_events: BTreeMap<String, BTreeSet<u64>>,
    /// Each status the flow posted, by repository, and when.
    #[serde(default)]
    pub owned_statuses: BTreeMap<String, BTreeMap<u64, u64>>,
    #[serde(default)]
    pub failures: BTreeMap<String, BTreeMap<u64, u32>>,
    pub waits: BTreeMap<String, BTreeMap<u64, u64>>,
    #[serde(default)]
    pub recovery: BTreeMap<String, Recovery>,
    #[serde(default)]
    pub limited: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_pause: Option<Pause>,
}

/// The deliveries as a conaryd before `flow.db` kept them in
/// `deliveries.json`: each one's ID and when it came.
pub type LegacyDeliveries = BTreeMap<String, u64>;

impl LegacyMailbox {
    pub(crate) fn of(state: State, owned_statuses: BTreeMap<String, BTreeMap<u64, u64>>) -> Self {
        Self {
            pending: state.pending,
            running: state.running,
            status_events: state.status_events,
            owned_statuses,
            failures: state.failures,
            waits: state.waits,
            recovery: state.recovery,
            limited: state.limited,
            machine_pause: state.machine_pause,
        }
    }

    /// The mailbox without its owned statuses, and those apart.
    fn split(self) -> (State, BTreeMap<String, BTreeMap<u64, u64>>) {
        let state = State {
            pending: self.pending,
            running: self.running,
            status_events: self.status_events,
            failures: self.failures,
            waits: self.waits,
            recovery: self.recovery,
            limited: self.limited,
            machine_pause: self.machine_pause,
        };
        (state, self.owned_statuses)
    }
}

/// The `schema_meta` key of the digest of the last import of `name`.
pub(super) fn digest_key(name: &str) -> String {
    format!("legacy_{name}_sha256")
}

/// `path` with `suffix` after its name.
fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The legacy files waiting in `data` (both v1 mailbox/deliveries and v2
/// flow PR records/job sidecars) to be imported at the next open. Refuses
/// symlinks, special files, or foreign-owned directories/files loudly.
pub(crate) fn waiting(data: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    if legacy_flow::check_flow_root(data)? && check(&exporting_path(data))? {
        out.push(EXPORTING.to_owned());
    }
    for name in [EVENTS, DELIVERIES]
        .into_iter()
        .flat_map(|name| [name.to_owned(), format!("{name}.importing")])
    {
        if check(&data.join(&name))? {
            out.push(name);
        }
    }
    out.extend(legacy_flow::waiting(data)?);
    Ok(out)
}

/// Whether a legacy file at `path` is one this uid may import: a regular
/// file, not a symlink, of its own.
pub(super) fn check(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink()
                || !meta.file_type().is_file()
                || meta.uid() != conary_core::private::euid()
            {
                return Err(FlowDbError::Refused(format!(
                    "{} must be a regular file owned by the current user to be imported",
                    path.display()
                )));
            }
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// A rename this import made, to undo if it doesn't commit.
pub(super) struct Moved {
    pub(super) from: PathBuf,
    pub(super) to: PathBuf,
}

/// Imports the legacy files in `data` (v1 mailbox/deliveries and v2 flow PR
/// records/job sidecars) into the database, as the module says. Nothing when
/// there are none.
pub(crate) fn import(data: &Path, conn: &mut Connection) -> Result<()> {
    refuse_if_exporting(data)?;
    if waiting(data)?.is_empty() {
        return Ok(());
    }
    let mut moved = Vec::new();
    let mut staged = Vec::new();
    let mut touched_dirs = BTreeSet::new();
    touched_dirs.insert(data.to_path_buf());
    let done = import_in(data, conn, &mut moved, &mut staged, &mut touched_dirs);
    if let Err(e) = done {
        // Put back what was renamed, newest first, unless a file has come
        // in its place since.
        for Moved { from, to } in moved.iter().rev() {
            _ = keep(to, from);
        }
        return Err(e);
    }
    // After the commit, so a file put aside is always one imported; under
    // the write lock again, as every importer looks at the files under it,
    // so none finds one gone between seeing it and reading it.
    let lock = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for dir in &touched_dirs {
        sync_dir(dir)?;
    }
    for (importing, migrated) in staged {
        aside(&importing, &migrated)?;
    }
    for dir in &touched_dirs {
        sync_dir(dir)?;
    }
    lock.commit()?;
    Ok(())
}

fn import_in(
    data: &Path,
    conn: &mut Connection,
    moved: &mut Vec<Moved>,
    staged: &mut Vec<(PathBuf, PathBuf)>,
    touched_dirs: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = crate::flow::jobs::now();
    let mut details = Vec::new();
    for name in [EVENTS, DELIVERIES] {
        let live = data.join(name);
        let importing = data.join(format!("{name}.importing"));
        let migrated = data.join(format!("{name}.migrated"));
        if check(&live)? {
            if check(&importing)? {
                // An earlier one, the live file newer than it: kept aside.
                aside(&importing, &migrated)?;
            }
            fs::rename(&live, &importing)?;
            moved.push(Moved {
                from: live.clone(),
                to: importing.clone(),
            });
        }
        if !check(&importing)? {
            continue;
        }
        let bytes = fs::read(&importing)?;
        let digest = crate::attest::hex(&Sha256::digest(&bytes));
        let key = digest_key(name);
        let imported: Option<String> = tx
            .query_row(
                "SELECT value FROM schema_meta WHERE key = ?1",
                [&key],
                |r| r.get(0),
            )
            .optional()?;
        if imported.as_deref() != Some(digest.as_str()) {
            let what = |e: serde_json::Error| {
                FlowDbError::Refused(format!(
                    "{} doesn't read, so it isn't imported and conaryd doesn't start: {e}",
                    live.display()
                ))
            };
            let detail = if name == EVENTS {
                let mailbox: LegacyMailbox = serde_json::from_slice(&bytes).map_err(what)?;
                replace_mailbox(&tx, mailbox)?
            } else {
                let deliveries: LegacyDeliveries = serde_json::from_slice(&bytes).map_err(what)?;
                replace_deliveries(&tx, &deliveries)?
            };
            tx.execute(
                "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                params![key, digest],
            )?;
            details.push(format!("{name}: {detail}"));
        }
        staged.push((importing, migrated));
    }
    if let Some(flow_detail) = legacy_flow::import_in(data, &tx, moved, staged, touched_dirs, now)?
    {
        details.push(flow_detail);
    }
    if !details.is_empty() {
        tx.execute(
            "INSERT INTO schema_meta (key, value) VALUES ('legacy_imported_at', ?1)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [now.to_string()],
        )?;
        let why = Why::new(
            &format!("flow (uid {})", conary_core::private::euid()),
            "the flow state kept before flow.db, imported as flow.db is opened",
        )?;
        admin::audit(&tx, now, &why, "import-legacy", &details.join("; "))?;
    }
    tx.commit()?;
    Ok(())
}

/// Replaces the mailbox with `mailbox`: what it came to, for the audit.
fn replace_mailbox(conn: &Connection, mailbox: LegacyMailbox) -> Result<String> {
    let (state, owned) = mailbox.split();
    let old = mailbox::load(conn)?;
    let detail = format!(
        "{} pending, {} running, {} recovering, {} repositories with bookings, limited {:?}",
        state.pending.len(),
        state.running.len(),
        state.recovery.len(),
        state.waits.len(),
        state.limited
    );
    mailbox::save(conn, &old, &state)?;
    conn.execute("DELETE FROM owned_statuses", [])?;
    for (repo, ids) in &owned {
        for (id, at) in ids {
            conn.execute(
                "INSERT INTO owned_statuses (repo, status_id, expires_at) VALUES (?1, ?2, ?3)",
                params![
                    repo,
                    int(*id, "status ID")?,
                    int(at.saturating_add(OWNED_LIFETIME), "owned status's time")?
                ],
            )?;
        }
    }
    Ok(detail)
}

/// Replaces the deliveries with `deliveries`: what it came to, for the
/// audit.
fn replace_deliveries(conn: &Connection, deliveries: &LegacyDeliveries) -> Result<String> {
    conn.execute("DELETE FROM deliveries", [])?;
    for (id, at) in deliveries {
        conn.execute(
            "INSERT INTO deliveries (delivery_id, received_at, expires_at) VALUES (?1, ?2, ?3)",
            params![
                id,
                int(*at, "delivery time")?,
                int(at.saturating_add(LIFETIME), "delivery time")?
            ],
        )?;
    }
    Ok(format!("{} deliveries", deliveries.len()))
}

/// Moves `from` to `to`, or to `to` with `.1`, `.2` and on after it when
/// that's taken: never over a file. Openers that find one `.importing`
/// at once each put it aside, the one that imported it and one that takes
/// it for left by an open stopped after its commit: a name taken by
/// `from` itself, linked there by the other between its link and its
/// unlink, is the file put aside already, so only `from`'s name goes, and
/// it's kept once.
pub(super) fn aside(from: &Path, to: &Path) -> Result<()> {
    for n in 0u32.. {
        let target = match n {
            0 => to.to_path_buf(),
            n => suffixed(to, &format!(".{n}")),
        };
        match keep(from, &target) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if same_file(from, &target)? {
                    return match fs::remove_file(from) {
                        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
                        _ => Ok(()),
                    };
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
    unreachable!("a free name comes before u32 runs out")
}

/// Whether `a` and `b` are one file, two names of one inode; not when
/// either is gone.
fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    let meta = |p: &Path| match fs::symlink_metadata(p) {
        Ok(m) => Ok(Some((m.dev(), m.ino()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    Ok(match (meta(a)?, meta(b)?) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    })
}

/// Moves `from` to `to` unless there's a file at `to`: linked, then
/// unlinked, so it's never over one.
fn keep(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)?;
    fs::remove_file(from)
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// What `cn flow export-legacy` wrote.
#[derive(Debug, Clone, Serialize)]
pub struct Exported {
    pub events: PathBuf,
    pub deliveries: PathBuf,
    pub repos: usize,
    pub delivery_count: usize,
    pub pr_records: usize,
    pub jobs: usize,
}

/// Writes `events.json`, `deliveries.json`, and active v2 flow PR records and
/// job sidecars in `data` from `conn`, each whole and renamed into place, for
/// a conaryd from before `flow.db` (or `flow.db` v1). Refused while a worker
/// runs the mailbox, and over legacy files already there unless `force`.
pub(crate) fn export(
    data: &Path,
    conn: &mut Connection,
    force: bool,
    why: &Why,
) -> Result<Exported> {
    let _lock = WorkerLock::take(data)?;
    let marker = exporting_path(data);
    if legacy_flow::check_flow_root(data)? {
        check(&marker)?;
    }
    let there = waiting(data)?;
    if !there.is_empty() && !force {
        return Err(FlowDbError::Refused(format!(
            "{} already has {}: --force writes over them",
            data.display(),
            there.join(", ")
        )));
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = crate::flow::jobs::now();
    let mailbox = LegacyMailbox::of(mailbox::load(&tx)?, mailbox::owned_all(&tx)?);
    let deliveries = all_deliveries(&tx)?;
    let (events_path, deliveries_path) = (data.join(EVENTS), data.join(DELIVERIES));
    let stale_importing: Vec<PathBuf> = if force {
        [EVENTS, DELIVERIES]
            .into_iter()
            .map(|name| data.join(format!("{name}.importing")))
            .collect()
    } else {
        Vec::new()
    };
    for stale in &stale_importing {
        check(stale)?;
    }
    legacy_flow::precheck_export(data, force)?;
    // Write and fsync `.exporting` BEFORE modifying any live legacy file so an
    // interrupted export is refused by import and mutations until `--force`
    // completes cleanly.
    legacy_flow::write_exact(&marker, b"exporting\n")?;
    let repos = mailbox.pending.len() + mailbox.running.len() + mailbox.waits.len();
    // Under the worker's lock, as every writer of the data directory's
    // temporaries is.
    persist::save(&events_path, &mailbox).map_err(|e| FlowDbError::Io(io::Error::other(e)))?;
    persist::save(&deliveries_path, &deliveries)
        .map_err(|e| FlowDbError::Io(io::Error::other(e)))?;
    let mut removed_importing = false;
    for stale in &stale_importing {
        match fs::remove_file(stale) {
            Ok(()) => removed_importing = true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    if removed_importing {
        sync_dir(data)?;
    }
    let (pr_records, jobs) = legacy_flow::export_in(data, &tx, now, force)?;
    admin::audit(
        &tx,
        now,
        why,
        "export-legacy",
        &format!(
            "{} pending, {} running, {} deliveries, {pr_records} PR records, {jobs} jobs",
            mailbox.pending.len(),
            mailbox.running.len(),
            deliveries.len()
        ),
    )?;
    tx.commit()?;
    fs::remove_file(&marker)?;
    sync_dir(&data.join("flow"))?;
    Ok(Exported {
        events: events_path,
        deliveries: deliveries_path,
        repos,
        delivery_count: deliveries.len(),
        pr_records,
        jobs,
    })
}

/// Every delivery the database holds, expired or not, as the file kept
/// them.
pub(crate) fn all_deliveries(conn: &Connection) -> Result<LegacyDeliveries> {
    let mut stmt = conn.prepare("SELECT delivery_id, received_at FROM deliveries")?;
    let mut rows = stmt.query([])?;
    let mut out = LegacyDeliveries::new();
    while let Some(row) = rows.next()? {
        out.insert(row.get(0)?, super::uint(row.get(1)?, "delivery time")?);
    }
    Ok(out)
}
