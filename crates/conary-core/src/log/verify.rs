//! Verifying the whole log, as `cn verify` does: against the ledger's
//! public key alone, trusting no mark, and against an anchor its caller
//! holds.
//!
//! A fast verification checks every checkpoint's signature (loading the
//! manifest checks the newest's alone), the newest one's state against the
//! hash it signed, and every op of the active log after it, each signature
//! checked. A full one reads every sealed segment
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

/// Anchors to find as the log streams past them, in order.
struct Due {
    anchors: Vec<Anchor>,
    next: usize,
}

impl Due {
    fn new(anchors: impl IntoIterator<Item = Anchor>) -> Self {
        let mut anchors: Vec<Anchor> = anchors.into_iter().collect();
        anchors.sort_by_key(|a| a.seq);
        Self { anchors, next: 0 }
    }

    /// The log's `seq`th op is `id`.
    fn see(&mut self, seq: usize, id: OpId) -> Result<(), LogError> {
        while let Some(a) = self.anchors.get(self.next).copied()
            && a.seq <= seq
        {
            a.found((a.seq == seq).then_some(id))?;
            self.next += 1;
        }
        Ok(())
    }

    /// Every anchor was found.
    fn done(&self) -> Result<(), LogError> {
        match self.anchors.get(self.next) {
            Some(&a) => Err(LogError::Unanchored(a)),
            None => Ok(()),
        }
    }
}

/// Verifies the log at `dir` against `key`, and every one of `anchors` its
/// caller holds; `full` reads every sealed segment too.
pub fn verify(
    dir: &Path,
    key: &VerifyingKey,
    anchors: &[Anchor],
    full: bool,
) -> Result<Verified, LogError> {
    active::settled(dir, || {
        let mut active = Active::open(dir, key)?;
        let base = active.start.base;
        let sealed = base.map_or(0, |b| b.seq);
        let mut ops_read = 0;
        let mut segments = 0;
        let mut due = if full {
            Due::new(anchors.iter().copied())
        } else {
            let (below, above): (Vec<Anchor>, Vec<Anchor>) =
                anchors.iter().partition(|a| a.seq <= sealed);
            active::check_anchors(dir, key, base, &[], &below)?;
            Due::new(above)
        };
        if let Some(manifest) = &active.manifest {
            segments = manifest.segments.len();
            // The chain the checkpoints make, and the newest's signature,
            // were checked as the manifest loaded; here, every one's
            // signature, and their states (checking a state checks its
            // signature).
            if full {
                for sealed in &manifest.checkpoints {
                    checkpoint::check(dir, sealed, key)?;
                }
            } else if let Some((newest, older)) = manifest.checkpoints.split_last() {
                for sealed in older {
                    sealed.header.verify(key, &sealed.file)?;
                }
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
                        ops_read += 1;
                        due.see(seq, op.id)
                    },
                )?;
            }
        }
        let mut head = base;
        active.stream(
            key,
            None,
            true,
            || Ok(()),
            |_, seq, op| {
                head = Some(Anchor { seq, op: op.id });
                ops_read += 1;
                due.see(seq, op.id)
            },
        )?;
        due.done()?;
        Ok(Verified {
            head,
            segments,
            ops_read,
            full,
        })
    })
}
