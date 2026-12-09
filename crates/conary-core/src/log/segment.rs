//! Sealed segments: the log's ops as the active log held them, byte for
//! byte, zstd-compressed in `segments/ops-<first>-<last>.jsonl.zst`. So the
//! segments decompressed in order, then the active log, are the one log the
//! ledger would have had without them.
//!
//! A segment is read as the active log is ([`stream::stream_from`]), every
//! line's id, chain and schema checked. Its signatures are checked too,
//! unless the checkpoint sealing it vouches for its bytes: the ledger key
//! signed their BLAKE3, as a mark vouches for the active log's first bytes
//! ([`super::Mark`]). It's read once either way, hashed as it's read and
//! to its end whatever stopped the read, so a segment that doesn't hash as
//! signed fails the read, and what its ops gave count for nothing.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

use ed25519_dalek::VerifyingKey;
use serde::Deserialize;

use crate::id::OpId;
use crate::op::Op;

use super::checkpoint::LEVEL;
use super::manifest::{self, Manifest, SEGMENTS_DIR, Segment, segment_name};
use super::stream::{self, BUF_SIZE, Hashing};
use super::{Anchor, LogError, Tail};

/// How a read of a segment checks its ops' signatures.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signatures {
    /// Every one, as an audit does.
    Each,
    /// None the segment's signed hash vouches for: the bytes are hashed
    /// as they're read, and fail the read when they don't hash as signed.
    Sealed,
}

#[derive(Deserialize)]
struct At {
    op: AtOnly,
}

#[derive(Deserialize)]
struct AtOnly {
    at: i64,
}

/// Seals the first `len` bytes of the active log in `file`, ops
/// `first.0..=last.0`, the first after `parent`: compressed into their
/// segment, synced and put in place ([`manifest::place`]). The bytes must hash to `expected`,
/// what the writer verified, and the segment is read back and checked
/// before it's returned for the manifest to name.
pub(crate) fn seal(
    dir: &Path,
    file: &mut File,
    len: u64,
    expected: &blake3::Hash,
    first: (usize, OpId),
    last: (usize, OpId),
) -> Result<Segment, LogError> {
    let name = segment_name(first.0, last.0);
    let bad = |reason: &str| LogError::Sealed {
        what: name.clone(),
        reason: reason.to_owned(),
    };
    manifest::make_dir(&dir.join(SEGMENTS_DIR))?;
    let path = dir.join(&name);
    let suffix = getrandom::u64().map_err(|e| LogError::Io(io::Error::other(e)))?;
    let tmp = manifest::staged(&path, suffix);
    let mut hasher = blake3::Hasher::new();
    let (mut min_at, mut max_at, mut lines) = (i64::MAX, i64::MIN, 0usize);
    let written = (|| -> Result<(), LogError> {
        let mut zstd = zstd::Encoder::new(manifest::create_staged(&tmp)?, LEVEL)?;
        zstd.include_checksum(true)?;
        file.seek(SeekFrom::Start(0))?;
        let mut reader = BufReader::with_capacity(BUF_SIZE, (&mut *file).take(len));
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            if !line.ends_with(b"\n") {
                return Err(bad("the active log doesn't end on a whole line"));
            }
            let at: At = serde_json::from_slice(&line)
                .map_err(|_| bad("a line of the active log doesn't read"))?;
            min_at = min_at.min(at.op.at);
            max_at = max_at.max(at.op.at);
            lines += 1;
            hasher.update(&line);
            zstd.write_all(&line)?;
        }
        if hasher.finalize() != *expected {
            return Err(bad("the active log changed since it was verified"));
        }
        if lines != last.0 + 1 - first.0 {
            return Err(bad("the active log holds another count of ops"));
        }
        zstd.finish()?.sync_all()?;
        manifest::place(&tmp, &path, &name)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written?;
    let segment = Segment {
        file: name.clone(),
        first_seq: first.0,
        last_seq: last.0,
        first_op_id: first.1,
        last_op_id: last.1,
        bytes: len,
        blake3: expected.to_hex().to_string(),
        min_at,
        max_at,
    };
    if hash(dir, &segment)? != *expected {
        return Err(bad("it doesn't read back as written"));
    }
    Ok(segment)
}

/// The decompressed bytes of `segment`.
fn open(dir: &Path, segment: &Segment) -> Result<impl Read, LogError> {
    let file = File::open(dir.join(&segment.file))?;
    Ok(zstd::Decoder::new(file)?)
}

/// BLAKE3 of the decompressed bytes of `segment`, streamed.
pub(super) fn hash(dir: &Path, segment: &Segment) -> Result<blake3::Hash, LogError> {
    let mut hasher = blake3::Hasher::new();
    io::copy(&mut open(dir, segment)?, &mut hasher)?;
    Ok(hasher.finalize())
}

/// Streams the ops of every sealed segment from the `from`th on, in order,
/// to `sink` those after `after` (whose op must be the one at its seq, when
/// a segment holds it), each segment checked against the manifest and the
/// checkpoint that sealed it: its bytes' hash, its first op's parent, its
/// count, ids and times. A segment's ops reach `sink` as it's read, before
/// its hash is known: a read that fails took nothing `sink` may keep.
pub(crate) fn stream<E: From<LogError>>(
    dir: &Path,
    key: &VerifyingKey,
    manifest: &Manifest,
    from: usize,
    after: Option<Anchor>,
    signatures: Signatures,
    mut sink: impl FnMut(usize, Op) -> Result<(), E>,
) -> Result<(), E> {
    for i in from..manifest.segments.len() {
        stream_one(dir, key, manifest, i, signatures, |seq, op| match after {
            Some(a) if seq < a.seq => Ok(()),
            Some(a) if seq == a.seq => {
                if op.id == a.op {
                    Ok(())
                } else {
                    Err(LogError::Unanchored(a).into())
                }
            }
            _ => sink(seq, op),
        })?;
    }
    Ok(())
}

/// Streams every op of the `i`th sealed segment to `sink`, the segment
/// checked as [`stream`] checks it, in one pass. Whatever stops the read
/// (a line that doesn't verify, `sink` failing or done), the rest of the
/// segment is hashed too, and a segment that doesn't hash as signed fails
/// it first: an error reading it, then its hash, then whatever stopped it.
fn stream_one<E: From<LogError>>(
    dir: &Path,
    key: &VerifyingKey,
    manifest: &Manifest,
    i: usize,
    signatures: Signatures,
    mut sink: impl FnMut(usize, Op) -> Result<(), E>,
) -> Result<(), E> {
    let segment = &manifest.segments[i];
    let bad = |reason: &str| LogError::Sealed {
        what: segment.file.clone(),
        reason: reason.to_owned(),
    };
    let unchecked = match signatures {
        Signatures::Each => 0,
        Signatures::Sealed => u64::MAX,
    };
    let mut bytes = Hashing::new(open(dir, segment)?);
    let (mut min_at, mut max_at) = (i64::MAX, i64::MIN);
    let mut ids: Option<(OpId, OpId)> = None;
    let streamed = stream::stream_lines(
        &mut bytes,
        key,
        segment.first_seq - 1,
        manifest.before(i),
        None,
        false,
        unchecked,
        |seq, op| {
            min_at = min_at.min(op.op.at);
            max_at = max_at.max(op.op.at);
            ids = Some((ids.map_or(op.id, |(f, _)| f), op.id));
            sink(seq, op)
        },
    );
    let drained = io::copy(&mut bytes, &mut io::sink());
    if let Some(e) = bytes.failed.take() {
        return Err(LogError::Io(e).into());
    }
    drained.map_err(LogError::from)?;
    if bytes.len != segment.bytes || bytes.hasher.finalize().to_hex().as_str() != segment.blake3 {
        return Err(bad("its bytes don't hash as its checkpoint signed").into());
    }
    let streamed = streamed?;
    if streamed.tail != Tail::Whole || streamed.whole_len != segment.bytes {
        return Err(bad("its bytes don't hash as its checkpoint signed").into());
    }
    if ids != Some((segment.first_op_id, segment.last_op_id))
        || streamed.count != segment.last_seq + 1 - segment.first_seq
        || (min_at, max_at) != (segment.min_at, segment.max_at)
    {
        return Err(bad("its ops aren't the ones the manifest names").into());
    }
    Ok(())
}

/// Whether the sealed segments `manifest` names hold every one of
/// `anchors`: each segment that holds one read once, vouched for by its
/// checkpoint.
pub(crate) fn check_anchors(
    dir: &Path,
    key: &VerifyingKey,
    manifest: &Manifest,
    anchors: &[Anchor],
) -> Result<(), LogError> {
    let mut reads: Vec<(usize, Vec<Anchor>)> = Vec::new();
    for &a in anchors {
        let Some((i, segment)) = manifest.segment_of(a.seq) else {
            return Err(LogError::Unanchored(a));
        };
        if a.seq == segment.last_seq {
            a.found(Some(segment.last_op_id))?;
            continue;
        }
        match reads.iter_mut().find(|(j, _)| *j == i) {
            Some((_, wanted)) => wanted.push(a),
            None => reads.push((i, vec![a])),
        }
    }
    reads.sort_by_key(|(i, _)| *i);
    for (i, wanted) in reads {
        let mut found = 0;
        stream_one(dir, key, manifest, i, Signatures::Sealed, |seq, op| {
            for a in wanted.iter().filter(|a| a.seq == seq) {
                a.found(Some(op.id))?;
                found += 1;
            }
            Ok::<(), LogError>(())
        })?;
        debug_assert_eq!(found, wanted.len());
    }
    Ok(())
}
