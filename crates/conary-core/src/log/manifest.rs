//! What of the log is sealed: `manifest.json`, beside the log, naming each
//! sealed segment (`segments/ops-<first>-<last>.jsonl.zst`) and the signed
//! checkpoint written with it (`checkpoints/ckpt-<last>.json.zst`), oldest
//! first. The log is its segments, in order, then the active `ops.jsonl`,
//! whose first op comes after the newest checkpoint's.
//!
//! The manifest is renamed into place whole, so it's what commits a
//! rotation ([`super::rotate`]): a segment or checkpoint it doesn't name was
//! never sealed. It isn't signed, so it's trusted for nothing on its own:
//! [`Manifest::load`] checks that each checkpoint it names signs the BLAKE3
//! of the one before it, and the newest's signature against the ledger's
//! key, which so vouches for every one before it; and every segment entry
//! against the checkpoint that seals it, and a segment's bytes are held to
//! the hash that checkpoint signed when it's read. An older checkpoint's own
//! signature is checked when its state is read, and by a verification. So
//! a manifest rewritten can only make the log fail to verify.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};

use crate::id::OpId;

use super::checkpoint::Header;
use super::{Anchor, LogError, replacement, sync_dir};

pub(crate) const MANIFEST_FILE: &str = crate::layout::MANIFEST_FILE;
pub(crate) const SEGMENTS_DIR: &str = crate::layout::SEGMENTS_DIR;
pub(crate) const CHECKPOINTS_DIR: &str = crate::layout::CHECKPOINTS_DIR;
/// The manifest's own format.
pub(crate) const FORMAT: u32 = 1;
/// What the sealed files and their directories are made with, whatever the
/// umask: every reader of the log can read them, as it reads the log.
pub(crate) const FILE_MODE: u32 = 0o644;
pub(crate) const DIR_MODE: u32 = 0o755;

/// One sealed segment: the log's ops `first_seq..=last_seq`, as the log held
/// them, byte for byte, compressed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    /// Its path, from the ledger's directory.
    pub file: String,
    pub first_seq: usize,
    pub last_seq: usize,
    pub first_op_id: OpId,
    pub last_op_id: OpId,
    /// How many bytes its ops are, uncompressed.
    pub bytes: u64,
    /// BLAKE3 of those bytes, in hex.
    pub blake3: String,
    /// The earliest and latest `at` of its ops.
    pub min_at: i64,
    pub max_at: i64,
}

/// One signed checkpoint: its header, as it's signed, and where it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sealed {
    /// Its path, from the ledger's directory.
    pub file: String,
    #[serde(flatten)]
    pub header: Header,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format_version: u32,
    pub segments: Vec<Segment>,
    pub checkpoints: Vec<Sealed>,
}

/// The manifest's file: inode, size and change time. When it hasn't moved,
/// nothing was sealed since.
pub(crate) type Stamp = Option<(u64, u64, i64, i64)>;

pub(crate) fn stamp(dir: &Path) -> Stamp {
    fs::metadata(dir.join(MANIFEST_FILE))
        .ok()
        .map(|m| (m.ino(), m.len(), m.ctime(), m.ctime_nsec()))
}

/// The file a segment of ops `first..=last` is sealed in, from the ledger's
/// directory. Seqs are zero-padded, so the names sort as the log runs.
pub(crate) fn segment_name(first: usize, last: usize) -> String {
    format!("{SEGMENTS_DIR}/ops-{first:012}-{last:012}.jsonl.zst")
}

/// The file the checkpoint at `seq` is written in, from the ledger's
/// directory.
pub(crate) fn checkpoint_name(seq: usize) -> String {
    format!("{CHECKPOINTS_DIR}/ckpt-{seq:012}.json.zst")
}

fn corrupt(reason: impl Into<String>) -> LogError {
    LogError::Sealed {
        what: MANIFEST_FILE.into(),
        reason: reason.into(),
    }
}

impl Manifest {
    /// The manifest beside the log at `dir`, if anything was ever sealed,
    /// once the chain its checkpoints make holds and the newest's signature
    /// verifies against `key`: one signature, however many there are.
    pub fn load(dir: &Path, key: &VerifyingKey) -> Result<Option<Self>, LogError> {
        let text = match fs::read(dir.join(MANIFEST_FILE)) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let manifest: Self =
            serde_json::from_slice(&text).map_err(|e| corrupt(format!("doesn't read: {e}")))?;
        manifest.check_shape()?;
        if let Some(newest) = manifest.checkpoints.last() {
            newest.header.verify(key, &newest.file)?;
        }
        Ok(Some(manifest))
    }

    /// Refuses a manifest whose format isn't this one's, or whose segments
    /// don't run on from each other, each sealed by its checkpoint, each
    /// checkpoint one this build reads, naming the one before it by its seq
    /// and its digest.
    fn check_shape(&self) -> Result<(), LogError> {
        if self.format_version != FORMAT {
            return Err(corrupt(format!(
                "format {} isn't {FORMAT}, the one this build reads",
                self.format_version
            )));
        }
        if self.segments.len() != self.checkpoints.len() {
            return Err(corrupt("its segments and checkpoints don't pair up"));
        }
        let mut next = 1;
        let mut prev: Option<&Header> = None;
        for (s, c) in self.segments.iter().zip(&self.checkpoints) {
            let h = &c.header;
            h.readable(&c.file)?;
            if s.first_seq != next || s.last_seq < s.first_seq {
                return Err(corrupt(format!(
                    "segment {} doesn't start at op {next}",
                    s.file
                )));
            }
            if s.file != segment_name(s.first_seq, s.last_seq) || c.file != checkpoint_name(h.seq) {
                return Err(corrupt(format!("{} or {} is misnamed", s.file, c.file)));
            }
            if h.seq != s.last_seq
                || h.head_op_id != s.last_op_id
                || h.segment_blake3 != s.blake3
                || (h.min_at, h.max_at) != (s.min_at, s.max_at)
                || h.prev_checkpoint != prev.map(|p| p.seq)
                || h.prev_blake3 != prev.map(Header::digest)
            {
                return Err(corrupt(format!(
                    "checkpoint {} doesn't seal segment {}",
                    c.file, s.file
                )));
            }
            prev = Some(h);
            next = s.last_seq + 1;
        }
        Ok(())
    }

    /// The last op sealed, what the active log comes after: its
    /// checkpoint's, verified when the manifest was loaded.
    pub fn base(&self) -> Option<Anchor> {
        self.checkpoints.last().map(|newest| Anchor {
            seq: newest.header.seq,
            op: newest.header.head_op_id,
        })
    }

    /// The segment holding op `seq`.
    pub(crate) fn segment_of(&self, seq: usize) -> Option<(usize, &Segment)> {
        self.segments
            .iter()
            .enumerate()
            .find(|(_, s)| (s.first_seq..=s.last_seq).contains(&seq))
    }

    /// Where a sealed segment ends whose last op is `id`: the start of a
    /// log that comes after it.
    pub(crate) fn boundary(&self, id: OpId) -> Option<Anchor> {
        self.segments
            .iter()
            .find(|s| s.last_op_id == id)
            .map(|s| Anchor {
                seq: s.last_seq,
                op: s.last_op_id,
            })
    }

    /// The op before segment `i`'s first: the last of the one before it.
    pub(crate) fn before(&self, i: usize) -> Option<OpId> {
        i.checked_sub(1).map(|p| self.segments[p].last_op_id)
    }

    /// The newest checkpoint no op up to which was recorded past `at`: the
    /// latest a read of the ledger as it stood at `at` can start from. A
    /// clock that stepped back can put an op before an earlier one's time,
    /// so it goes by the latest time of every op up to it. The times are
    /// the ones each checkpoint signed, which the newest vouched for when
    /// the manifest was loaded.
    pub(crate) fn checkpoint_by(&self, at: i64) -> Option<&Sealed> {
        let mut latest = i64::MIN;
        let mut found = None;
        for (s, c) in self.segments.iter().zip(&self.checkpoints) {
            latest = latest.max(s.max_at);
            if latest > at {
                break;
            }
            found = Some(c);
        }
        found
    }
}

/// Makes `dir` (a sealed files' directory) with its mode, whatever the
/// umask, and syncs its entry.
pub(crate) fn make_dir(dir: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(DIR_MODE).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
        Err(e) => return Err(e),
    }
    let mode = fs::metadata(dir)?.permissions().mode() & 0o7777;
    if mode & DIR_MODE != DIR_MODE {
        fs::set_permissions(dir, Permissions::from_mode(mode | DIR_MODE))?;
    }
    sync_dir(super::parent_of(dir))
}

/// A file to write a sealed file's bytes into before it's put in place
/// ([`place`]): new, with the sealed files' mode whatever the umask.
pub(crate) fn create_staged(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(path)?;
    file.set_permissions(Permissions::from_mode(FILE_MODE))?;
    Ok(file)
}

/// The name a sealed file at `path` is written under first: hidden, with
/// `suffix` in 16 hex digits and `.new`, so a sweep knows it for its own.
pub(crate) fn staged(path: &Path, suffix: u64) -> PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    replacement(&super::parent_of(path).join(name), suffix)
}

/// Puts `tmp`, a sealed file staged and synced, in place at `path`, the
/// file `what` names, never over a file already there: one a rotation that
/// never committed left, which nothing removes or replaces. It stands, and
/// `tmp` goes, when it holds the same bytes decompressed; when it holds
/// others, nothing is sealed over it.
pub(crate) fn place(tmp: &Path, path: &Path, what: &str) -> Result<(), LogError> {
    match fs::hard_link(tmp, path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            // One that doesn't read holds other bytes too.
            if !same_decompressed(tmp, path).unwrap_or(false) {
                return Err(LogError::Sealed {
                    what: what.to_owned(),
                    reason: "a sealed file the manifest doesn't name is there, holding \
                             other bytes: it's kept, and nothing is sealed over it"
                        .into(),
                });
            }
        }
        Err(e) => return Err(e.into()),
    }
    fs::remove_file(tmp)?;
    sync_dir(super::parent_of(path))?;
    Ok(())
}

/// Whether the zstd files `a` and `b` decompress to the same bytes, read a
/// buffer at a time.
fn same_decompressed(a: &Path, b: &Path) -> io::Result<bool> {
    let mut a = BufReader::new(zstd::Decoder::new(File::open(a)?)?);
    let mut b = BufReader::new(zstd::Decoder::new(File::open(b)?)?);
    loop {
        let (x, y) = (a.fill_buf()?, b.fill_buf()?);
        if x.is_empty() || y.is_empty() {
            return Ok(x.is_empty() && y.is_empty());
        }
        let n = x.len().min(y.len());
        if x[..n] != y[..n] {
            return Ok(false);
        }
        a.consume(n);
        b.consume(n);
    }
}

impl Manifest {
    /// Puts this manifest in place beside the log: the commit point of a
    /// rotation.
    pub(crate) fn save(&self, dir: &Path) -> Result<(), LogError> {
        let mut text = serde_json::to_vec_pretty(self).map_err(|e| LogError::Io(e.into()))?;
        text.push(b'\n');
        let suffix = getrandom::u64().map_err(|e| LogError::Io(io::Error::other(e)))?;
        let path = dir.join(MANIFEST_FILE);
        let tmp = replacement(&path, suffix);
        let written = (|| {
            let mut file = create_staged(&tmp)?;
            file.write_all(&text)?;
            file.sync_all()?;
            fs::rename(&tmp, &path)?;
            sync_dir(dir)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        Ok(written?)
    }
}
