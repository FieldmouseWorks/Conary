//! Verifying the whole log, as `cn verify` does: against the ledger's
//! public key alone, trusting no mark, and against an anchor its caller
//! holds.
//!
//! A fast verification checks every checkpoint's signature, the newest
//! one's state against the hash it signed, and every op of the active log
//! after it, each signature checked. A full one reads every sealed segment
//! as well, each op's id, chain and signature, each segment's bytes against
//! the hash its checkpoint signed, and every checkpoint's state against its
//! own. Either streams: what it holds doesn't grow with the log.

use std::path::Path;

use ed25519_dalek::VerifyingKey;

use crate::id::OpId;

use super::active::{self, Active};
use super::{Anchor, LogError, checkpoint, segment};

/// What a verification read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// The last op of the log.
    pub head: Option<Anchor>,
    /// The sealed segments, all of them read when `full`.
    pub segments: usize,
    /// The ops read, op by op.
    pub ops_read: usize,
    pub full: bool,
}

/// Verifies the log at `dir` against `key`, and `anchor` when its caller
/// holds one; `full` reads every sealed segment too.
pub fn verify(
    dir: &Path,
    key: &VerifyingKey,
    anchor: Option<Anchor>,
    full: bool,
) -> Result<Verified, LogError> {
    active::settled(dir, || {
        let mut active = Active::open(dir, key)?;
        let base = active.start.base;
        let mut saw: Option<OpId> = None;
        let mut ops_read = 0;
        let mut segments = 0;
        if let Some(manifest) = &active.manifest {
            segments = manifest.segments.len();
            for sealed in &manifest.checkpoints {
                if full {
                    checkpoint::check(dir, sealed, key)?;
                } else {
                    sealed.header.verify(key, &sealed.file)?;
                }
            }
            if !full && let Some(newest) = manifest.checkpoints.last() {
                checkpoint::check(dir, newest, key)?;
            }
            if full {
                segment::stream(
                    dir,
                    key,
                    manifest,
                    0,
                    None,
                    segment::Signatures::Each,
                    |seq, op| {
                        if anchor.is_some_and(|a| a.seq == seq) {
                            saw = Some(op.id);
                        }
                        ops_read += 1;
                        Ok::<(), LogError>(())
                    },
                )?;
            } else if let Some(a) = anchor
                && base.is_some_and(|b| a.seq <= b.seq)
            {
                saw = active::op_at(dir, key, base, &[], a.seq)?;
            }
        }
        let mut head = base;
        active.stream(
            key,
            None,
            true,
            || Ok(()),
            |_, seq, op| {
                if anchor.is_some_and(|a| a.seq == seq) {
                    saw = Some(op.id);
                }
                head = Some(Anchor { seq, op: op.id });
                ops_read += 1;
                Ok::<(), LogError>(())
            },
        )?;
        if let Some(a) = anchor {
            a.found(saw)?;
        }
        Ok(Verified {
            head,
            segments,
            ops_read,
            full,
        })
    })
}
