//! A signed checkpoint: the whole ledger as it stood at the last op of a
//! sealed segment, so a reader starts from it rather than replaying every
//! op before it.
//!
//! Its file, `checkpoints/ckpt-<seq>.json.zst`, is compressed JSON: one line
//! with its [`Header`], then the ledger's state ([`Ledger::state_json`]).
//! The header names the op it was taken at (`seq`, `head_op_id`), the
//! checkpoint before it (`prev_checkpoint`) and the BLAKE3 of that one's
//! signed message (`prev_blake3`), the BLAKE3 of the segment it seals and of
//! the state's bytes, and the ledger key's signature over all of that under
//! a header of its own, so it's never an op's or a mark's. So the
//! checkpoints are a chain: the newest, signed, vouches for every one
//! before it, and through their segments' hashes for every sealed op. The
//! state comes after the header, so its hash is checked as it streams.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::marker::PhantomData;
use std::path::Path;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::de::{DeserializeOwned, DeserializeSeed};
use serde::{Deserialize, Serialize};

use crate::id::OpId;

use super::manifest::{self, CHECKPOINTS_DIR, Sealed, Segment, checkpoint_name};
use super::stream::Hashing;
use super::{LogError, hex, parse_sig};

/// What a checkpoint's file holds, as this build writes and reads it.
pub(crate) const FORMAT: u32 = 1;
/// Opens every checkpoint's signed message.
const DOMAIN: &str = "conary ledger checkpoint v1";
/// zstd's level for sealed files: its default. A higher one compresses the
/// log's hex ids and signatures little better and takes several times as
/// long, under the writer's lock.
pub(crate) const LEVEL: i32 = 3;

/// What a checkpoint says of itself, signed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub format_version: u32,
    /// The op it was taken at, from 1.
    pub seq: usize,
    pub head_op_id: OpId,
    /// The checkpoint before it, by its seq.
    pub prev_checkpoint: Option<usize>,
    /// BLAKE3 of that checkpoint's signed message ([`Header::digest`]), in
    /// hex.
    pub prev_blake3: Option<String>,
    /// BLAKE3 of the uncompressed bytes of the segment it seals, in hex.
    pub segment_blake3: String,
    /// The earliest and latest `at` of that segment's ops, which a read at
    /// a time picks its checkpoint by.
    pub min_at: i64,
    pub max_at: i64,
    /// BLAKE3 of the state's bytes, in hex.
    pub state_blake3: String,
    /// The ledger key's signature over [`Header::message`], in hex.
    pub sig: String,
}

impl Header {
    /// The bytes its signature is over: every field but the signature.
    fn message(&self) -> String {
        let prev = self
            .prev_checkpoint
            .map_or_else(|| "none".to_owned(), |p| p.to_string());
        let prev_blake3 = self.prev_blake3.as_deref().unwrap_or("none");
        format!(
            "{DOMAIN}\nformat_version {}\nseq {}\nhead_op_id {}\nprev_checkpoint {prev}\nprev_blake3 {prev_blake3}\nsegment_blake3 {}\nmin_at {}\nmax_at {}\nstate_blake3 {}\n",
            self.format_version,
            self.seq,
            self.head_op_id,
            self.segment_blake3,
            self.min_at,
            self.max_at,
            self.state_blake3
        )
    }

    /// BLAKE3 of its signed message, in hex: what the checkpoint after it
    /// signs as its `prev_blake3`.
    pub(crate) fn digest(&self) -> String {
        blake3::hash(self.message().as_bytes()).to_hex().to_string()
    }

    /// Its signature, once its format is one this build reads and the
    /// signature is one at all; `file` names it in the error.
    pub(crate) fn readable(&self, file: &str) -> Result<Signature, LogError> {
        let bad = |reason: &str| LogError::Sealed {
            what: file.to_owned(),
            reason: reason.to_owned(),
        };
        if self.format_version != FORMAT {
            return Err(bad("its format isn't one this build reads"));
        }
        parse_sig(&self.sig).ok_or_else(|| bad("its signature isn't 64 hex bytes"))
    }

    /// Whether its signature verifies against `key`; `file` names it in the
    /// error.
    pub(crate) fn verify(&self, key: &VerifyingKey, file: &str) -> Result<(), LogError> {
        let sig = self.readable(file)?;
        key.verify_strict(self.message().as_bytes(), &sig)
            .map_err(|_| LogError::Sealed {
                what: file.to_owned(),
                reason: "its signature doesn't verify against the ledger's key".into(),
            })
    }
}

/// BLAKE3 of the state's bytes as a checkpoint writes them.
fn state_hash(state: &str) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(state.as_bytes());
    hasher.update(b"\n");
    hasher.finalize()
}

/// Writes the checkpoint sealing `segment`, at its last op, after `prev`,
/// the newest one before it, holding `state`, and signs it with `key`. It's read back and
/// checked before it's returned, for the manifest to name.
pub(crate) fn write(
    dir: &Path,
    key: &SigningKey,
    segment: &Segment,
    prev: Option<&Header>,
    state: &str,
) -> Result<Sealed, LogError> {
    let seq = segment.last_seq;
    let mut header = Header {
        format_version: FORMAT,
        seq,
        head_op_id: segment.last_op_id,
        prev_checkpoint: prev.map(|h| h.seq),
        prev_blake3: prev.map(Header::digest),
        segment_blake3: segment.blake3.clone(),
        min_at: segment.min_at,
        max_at: segment.max_at,
        state_blake3: state_hash(state).to_hex().to_string(),
        sig: String::new(),
    };
    header.sig = hex(&key.sign(header.message().as_bytes()).to_bytes());
    let line = serde_json::to_string(&header).map_err(|e| LogError::Io(e.into()))?;
    let sealed = Sealed {
        file: checkpoint_name(seq),
        header,
    };
    manifest::make_dir(&dir.join(CHECKPOINTS_DIR))?;
    let path = dir.join(&sealed.file);
    let suffix = getrandom::u64().map_err(|e| LogError::Io(io::Error::other(e)))?;
    let tmp = manifest::staged(&path, suffix);
    let written = (|| -> Result<(), LogError> {
        let file = manifest::create_staged(&tmp)?;
        let mut zstd = zstd::Encoder::new(file, LEVEL)?;
        zstd.include_checksum(true)?;
        zstd.write_all(line.as_bytes())?;
        zstd.write_all(b"\n")?;
        zstd.write_all(state.as_bytes())?;
        zstd.write_all(b"\n")?;
        zstd.finish()?.sync_all()?;
        manifest::place(&tmp, &path, &sealed.file)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written?;
    check(dir, &sealed, &key.verifying_key())?;
    Ok(sealed)
}

/// The header line of the checkpoint `sealed` names, and a reader of what
/// comes after it, once the header is the one the manifest holds and its
/// signature verifies.
fn open(
    dir: &Path,
    sealed: &Sealed,
    key: &VerifyingKey,
) -> Result<BufReader<zstd::Decoder<'static, BufReader<File>>>, LogError> {
    let bad = |reason: String| LogError::Sealed {
        what: sealed.file.clone(),
        reason,
    };
    sealed.header.verify(key, &sealed.file)?;
    let file = File::open(dir.join(&sealed.file))?;
    let mut reader = BufReader::new(zstd::Decoder::new(file)?);
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line)?;
    let header: Header =
        serde_json::from_slice(&line).map_err(|e| bad(format!("its header doesn't read: {e}")))?;
    if header != sealed.header {
        return Err(bad("its header isn't the one the manifest names".into()));
    }
    Ok(reader)
}

/// Checks the checkpoint `sealed` names, with memory that doesn't grow with
/// it: its signature, that its file holds that header, and that the state
/// after it hashes as signed.
pub(crate) fn check(dir: &Path, sealed: &Sealed, key: &VerifyingKey) -> Result<(), LogError> {
    let mut hashing = Hashing::new(open(dir, sealed, key)?);
    io::copy(&mut hashing, &mut io::sink())?;
    matches(sealed, &hashing.hasher.finalize())
}

fn matches(sealed: &Sealed, state: &blake3::Hash) -> Result<(), LogError> {
    if state.to_hex().as_str() == sealed.header.state_blake3 {
        Ok(())
    } else {
        Err(LogError::Sealed {
            what: sealed.file.clone(),
            reason: "its state doesn't hash as signed".into(),
        })
    }
}

/// Streams the state the checkpoint `sealed` names through `seed`, hashing
/// every byte of it to the end whatever stops `seed`, so bytes that don't
/// hash as signed fail first. A deserialization error (or one `seed` raised
/// through serde) is returned inside the outer `Ok` only once the state's
/// hash held.
pub(crate) fn load_with<T, S>(
    dir: &Path,
    sealed: &Sealed,
    key: &VerifyingKey,
    seed: S,
) -> Result<Result<T, serde_json::Error>, LogError>
where
    S: for<'de> DeserializeSeed<'de, Value = T>,
{
    let mut hashing = BufReader::new(Hashing::new(open(dir, sealed, key)?));
    let parsed = {
        let mut de = serde_json::Deserializer::from_reader(&mut hashing);
        seed.deserialize(&mut de)
            .and_then(|value| de.end().map(|()| value))
    };
    let drained = io::copy(&mut hashing, &mut io::sink());
    let mut hashing = hashing.into_inner();
    if let Some(e) = hashing.failed.take() {
        return Err(LogError::Io(e));
    }
    drained?;
    matches(sealed, &hashing.hasher.finalize())?;
    Ok(parsed)
}

/// The state the checkpoint `sealed` names holds, read as it streams and
/// kept only once all of it hashes as signed.
pub(crate) fn load<T: DeserializeOwned>(
    dir: &Path,
    sealed: &Sealed,
    key: &VerifyingKey,
) -> Result<T, LogError> {
    load_with(dir, sealed, key, PhantomData::<T>)?.map_err(|e| LogError::Sealed {
        what: sealed.file.clone(),
        reason: format!("its state doesn't read: {e}"),
    })
}
