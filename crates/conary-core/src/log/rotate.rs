//! Rotation: the active log sealed into a segment, a signed checkpoint of
//! the ledger at its last op written beside it, and the active log started
//! again after it.
//!
//! A writer rotates under the lock, in steps, each durable before the next:
//!
//! 1. the active log's bytes, compressed into their segment, which is read
//!    back and checked;
//! 2. the checkpoint, signed, read back and checked;
//! 3. the manifest naming both, renamed into place: the rotation's commit;
//! 4. the verified mark removed, then the active log cut to nothing in
//!    place, so a writer still holding it open sees it shorter and reads it
//!    again rather than append where it was.
//!
//! A writer stopped before the commit leaves files the manifest doesn't
//! name, and the log as it was; one stopped after leaves an active log that
//! still holds what was sealed, which readers leave out
//! ([`super::active::Start`]). The next writer, under the lock, finishes
//! either ([`settle`]): nothing is lost and nothing read twice.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

use crate::op::Op;

use super::manifest::{self, CHECKPOINTS_DIR, MANIFEST_FILE, Manifest, SEGMENTS_DIR, Sealed};
use super::verified::MARK_FILE;
use super::{
    Anchor, LOG_FILE, LogError, OpLog, Writer, active, checkpoint, segment, stream, sync_dir,
};

/// When a writer rotates the active log: once it holds this many bytes, or
/// this many ops, whichever comes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rotation {
    pub max_bytes: u64,
    pub max_ops: usize,
}

impl Default for Rotation {
    fn default() -> Self {
        Self {
            max_bytes: 64 << 20,
            max_ops: 100_000,
        }
    }
}

/// A step of a rotation, for a test to stop it after, as a crash would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The segment is written; nothing names it.
    Sealed,
    /// The checkpoint is written too; nothing names either.
    Checkpointed,
    /// The manifest names both; the active log still holds their ops.
    Committed,
    /// The mark is gone too; the active log still holds their ops.
    Unmarked,
}

impl Writer<'_> {
    /// Whether the active log has reached `rotation`'s size.
    pub fn due(&self, rotation: Rotation) -> bool {
        let log = &*self.log;
        !log.ids.is_empty() && (log.len >= rotation.max_bytes || log.ids.len() >= rotation.max_ops)
    }

    /// Seals every op in the active log, `state` being the ledger they
    /// replay to ([`crate::ledger::Ledger::state_json`]), and starts the
    /// active log again after them. `None` when it holds none. A rotation
    /// that fails before it saves the manifest leaves the log as it was; one
    /// that fails saving it or after leaves this log poisoned until the lock
    /// is taken again, which finishes it.
    pub fn rotate(&mut self, state: &str) -> Result<Option<Sealed>, LogError> {
        let log = &mut *self.log;
        if log.poisoned {
            return Err(LogError::Poisoned);
        }
        let (Some(&first), Some(&last)) = (log.ids.first(), log.ids.last()) else {
            return Ok(None);
        };
        let sealed_before = log.base.map_or(0, |b| b.seq);
        let first = (sealed_before + 1, first);
        let last = (sealed_before + log.ids.len(), last);
        let mut manifest = Manifest::load(&log.dir)?.unwrap_or_else(Manifest::new);
        if manifest.base(&log.key.verifying_key())? != log.base {
            // The lock's held and the log caught up under it: only a
            // manifest changed by something else gets here.
            return Err(LogError::Sealed {
                what: MANIFEST_FILE.into(),
                reason: "it changed under the lock".into(),
            });
        }
        sweep(&log.dir, Some(&manifest), log.base)?;
        let hash = log.hasher.finalize();
        let segment = segment::seal(&log.dir, &mut log.file, log.len, &hash, first, last)?;
        log.crash(Step::Sealed)?;
        let prev = manifest.checkpoints.last().map(|c| c.header.seq);
        let sealed = checkpoint::write(&log.dir, &log.key, &segment, prev, state)?;
        log.crash(Step::Checkpointed)?;
        manifest.segments.push(segment);
        manifest.checkpoints.push(sealed.clone());
        // The manifest's rename commits it, and a failed save can't say
        // whether the rename happened (its directory's sync may be what
        // failed): from here a failure leaves the log to the next catch-up,
        // which finds the manifest as it is and finishes or forgets it.
        let cut = (|| {
            manifest.save(&log.dir)?;
            log.crash(Step::Committed)?;
            remove(&log.dir.join(MARK_FILE))?;
            log.crash(Step::Unmarked)?;
            log.file.set_len(0)?;
            log.file.sync_all()?;
            Ok::<(), LogError>(())
        })();
        if let Err(e) = cut {
            log.poisoned = true;
            return Err(e);
        }
        log.base = Some(Anchor {
            seq: last.0,
            op: last.1,
        });
        log.stamp = manifest::stamp(&log.dir);
        log.ids.clear();
        log.len = 0;
        log.hasher = blake3::Hasher::new();
        Ok(Some(sealed))
    }
}

impl Manifest {
    /// A manifest with nothing sealed yet.
    pub(crate) fn new() -> Self {
        Self {
            format_version: manifest::FORMAT,
            segments: Vec::new(),
            checkpoints: Vec::new(),
        }
    }
}

impl OpLog {
    /// Stops a rotation after `step` with an error, when a test asked.
    fn crash(&mut self, step: Step) -> Result<(), LogError> {
        #[cfg(test)]
        if self.crash_at == Some(step) {
            self.crash_at = None;
            return Err(LogError::Io(io::Error::other(format!(
                "crashed after {step:?}"
            ))));
        }
        let _ = step;
        Ok(())
    }

    /// Stops this log's next rotation after `step`, as a crash would.
    #[cfg(test)]
    pub(crate) fn crash_at(&mut self, step: Step) {
        self.crash_at = Some(step);
    }

    /// Catches up, under the lock, with a manifest that changed since this
    /// log last read it: the ops sealed since its head, read from their
    /// segments, then the active log's from the start. A rotation another
    /// writer left half done is finished first.
    pub(super) fn catch_up_sealed(&mut self) -> Result<Vec<Op>, LogError> {
        let key = self.key.verifying_key();
        let stamp = manifest::stamp(&self.dir);
        let manifest = Manifest::load(&self.dir)?;
        let base = match &manifest {
            Some(m) => m.base(&key)?,
            None => None,
        };
        let head = self.head();
        settle(&self.dir, manifest.as_ref(), base)?;
        if base == self.base {
            // The same seal, in a file put back.
            self.stamp = stamp;
            return Ok(Vec::new());
        }
        if let Some(h) = head
            && h.seq > base.map_or(0, |b| b.seq)
        {
            // What this log wrote and read isn't all sealed: the manifest
            // went back, or was replaced.
            return Err(LogError::Unanchored(h));
        }
        let mut ops = Vec::new();
        active::sealed_after(&self.dir, &key, manifest.as_ref(), head, |_, op| {
            ops.push(op);
            Ok::<(), LogError>(())
        })?;
        self.base = base;
        self.stamp = stamp;
        self.ids.clear();
        self.len = 0;
        self.hasher = blake3::Hasher::new();
        Ok(ops)
    }
}

/// Under the lock: finishes a rotation `manifest` committed whose writer
/// stopped before it cut the active log, and sweeps what one that never
/// committed left. The active log is cut only when it's the newest segment
/// byte for byte, and that segment, on disk, hashes as its checkpoint
/// signed: a log holding anything else, such as ops a writer that knows
/// nothing of segments appended, or whose segment is missing or damaged, is
/// refused rather than cut.
pub(crate) fn settle(
    dir: &Path,
    manifest: Option<&Manifest>,
    base: Option<Anchor>,
) -> Result<(), LogError> {
    sweep(dir, manifest, base)?;
    let (Some(base), Some(manifest)) = (base, manifest) else {
        return Ok(());
    };
    let mut file = match OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join(LOG_FILE))
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let start = active::start(&mut file, Some(manifest), Some(base))?;
    if start.file == start.base {
        return Ok(());
    }
    let refuse = |reason: &str| LogError::Sealed {
        what: LOG_FILE.into(),
        reason: format!("a rotation sealed it but didn't cut it, and {reason}"),
    };
    let newest = manifest.segments.len() - 1;
    let segment = &manifest.segments[newest];
    let sealed = blake3::Hash::from_hex(&segment.blake3)
        .map_err(|_| refuse("its segment's hash isn't one"))?;
    if start.file.map(|f| f.op) != manifest.before(newest) {
        return Err(refuse("it doesn't start where its segment does"));
    }
    let len = file.metadata()?.len();
    if len != segment.bytes || stream::hash_first(&mut file, len)? != Some(sealed) {
        return Err(refuse("it holds other bytes than its segment"));
    }
    if segment::hash(dir, segment)? != sealed {
        return Err(refuse("its segment doesn't hash as its checkpoint signed"));
    }
    remove(&dir.join(MARK_FILE))?;
    file.set_len(0)?;
    file.sync_all()?;
    Ok(())
}

/// Removes `path` if it's there, durably.
fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => sync_dir(super::parent_of(path)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The seqs a sealed file's name says it's of: a segment's first, or a
/// checkpoint's.
fn sealed_seq(dir: &str, name: &str) -> Option<usize> {
    let seq = match dir {
        SEGMENTS_DIR => name.strip_prefix("ops-")?.split_once('-')?.0,
        _ => name.strip_prefix("ckpt-")?.strip_suffix(".json.zst")?,
    };
    (seq.len() == 12 && seq.bytes().all(|b| b.is_ascii_digit()))
        .then(|| seq.parse().ok())
        .flatten()
}

/// Under the lock: removes what a rotation that never committed left in
/// the sealed directories, files staged and never renamed, and sealed files
/// past `base` the manifest doesn't name. Nothing else is touched.
fn sweep(dir: &Path, manifest: Option<&Manifest>, base: Option<Anchor>) -> io::Result<()> {
    let named: HashSet<&str> = manifest
        .map(|m| {
            m.segments
                .iter()
                .map(|s| s.file.as_str())
                .chain(m.checkpoints.iter().map(|c| c.file.as_str()))
                .collect()
        })
        .unwrap_or_default();
    let sealed = base.map_or(0, |b| b.seq);
    for sub in [SEGMENTS_DIR, CHECKPOINTS_DIR] {
        let entries = match fs::read_dir(dir.join(sub)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let mut removed = false;
        for entry in entries {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if named.contains(format!("{sub}/{name}").as_str()) {
                continue;
            }
            let debris = (name.starts_with('.') && name.ends_with(".new"))
                || sealed_seq(sub, &name).is_some_and(|seq| seq > sealed);
            if debris {
                fs::remove_file(entry.path())?;
                removed = true;
            }
        }
        if removed {
            File::open(dir.join(sub))?.sync_all()?;
        }
    }
    Ok(())
}
