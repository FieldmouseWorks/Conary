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
//! either ([`settle`]): nothing is lost and nothing read twice. No sealed
//! file is ever removed or replaced: one the manifest doesn't name stays
//! beside the active log holding its ops, and a log whose sealed files hold
//! ops nothing else does, its manifest missing or older, is refused
//! ([`check_sealed`]).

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
        sweep(&log.dir)?;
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
/// stopped before it cut the active log, and sweeps the files one staged
/// and never put in place. The active log is cut only when it's the newest
/// segment byte for byte, and that segment, on disk, hashes as its
/// checkpoint signed: a log holding anything else, such as ops a writer
/// that knows nothing of segments appended, or whose segment is missing or
/// damaged, is refused rather than cut. So is one [`check_sealed`] refuses.
pub(crate) fn settle(
    dir: &Path,
    manifest: Option<&Manifest>,
    base: Option<Anchor>,
) -> Result<(), LogError> {
    sweep(dir)?;
    let mut file = match OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join(LOG_FILE))
    {
        Ok(file) => Some(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    check_sealed(dir, base, file.as_mut())?;
    let (Some(base), Some(manifest), Some(mut file)) = (base, manifest, file) else {
        return Ok(());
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

/// Under the lock: removes the files a rotation staged and never put in
/// place (`.<name>.<hex>.new`). A sealed file is never removed, named by
/// the manifest or not: one a rotation that never committed left holds ops
/// the active log holds too, and a rotation sealing them again keeps it
/// ([`manifest::place`]).
fn sweep(dir: &Path) -> io::Result<()> {
    for sub in [SEGMENTS_DIR, CHECKPOINTS_DIR] {
        let mut removed = false;
        for name in names(dir, sub)? {
            if name.starts_with('.') && name.ends_with(".new") {
                fs::remove_file(dir.join(sub).join(&name))?;
                removed = true;
            }
        }
        if removed {
            File::open(dir.join(sub))?.sync_all()?;
        }
    }
    Ok(())
}

/// Refuses the log at `dir` when a sealed file there is past `base`, the
/// newest seal its manifest names, and the active log, `file`, holds no
/// op. A rotation that never committed leaves its sealed files only beside
/// the active log it copied, still holding their ops, and the active log
/// is cut only after the manifest names them; so with no op there, the
/// ops in such a file are held nowhere else, and the manifest is missing
/// or older than it. Nothing reads or writes the log, or removes the file,
/// until the manifest is put back.
pub(super) fn check_sealed(
    dir: &Path,
    base: Option<Anchor>,
    file: Option<&mut File>,
) -> Result<(), LogError> {
    if let Some(file) = file
        && active::holds_an_op(file)?
    {
        return Ok(());
    }
    let sealed = base.map_or(0, |b| b.seq);
    for sub in [SEGMENTS_DIR, CHECKPOINTS_DIR] {
        for name in names(dir, sub)? {
            if sealed_seq(sub, &name).is_some_and(|seq| seq > sealed) {
                return Err(LogError::Sealed {
                    what: format!("{sub}/{name}"),
                    reason: format!(
                        "it seals ops past op {sealed}, the last the manifest names, and \
                         the active log holds none: {MANIFEST_FILE} is missing or older \
                         than it"
                    ),
                });
            }
        }
    }
    Ok(())
}

/// The names in the sealed files' directory `sub` of `dir`, none when it
/// isn't there.
fn names(dir: &Path, sub: &str) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir.join(sub)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut names = Vec::new();
    for entry in entries {
        if let Some(name) = entry?.file_name().to_str() {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}
