//! Opening a [`Store`] without verifying or replaying its prefix under the
//! writer lock: [`Store::prepare`] reads, verifies and replays complete lines
//! before the lock is taken, and [`Store::open_prepared`] catches up only what
//! was appended since.

use std::collections::HashSet;
use std::path::Path;

use ed25519_dalek::{SigningKey, VerifyingKey};

use crate::ledger::Ledger;
use crate::log::{self, Anchor, Follow, Lock, LogError, OpLog};

use super::{Store, StoreError};

/// The log verified and replayed up to its last complete line before taking
/// the writer lock.
pub struct Prepared {
    log: log::Prepared,
    ledger: Ledger,
}

impl Prepared {
    /// The ledger `follow` verified under `key`, to open a store from without
    /// reading the log again ([`Store::open_prepared`]). `None` when it
    /// can't be read forward from.
    pub(crate) fn following(follow: Follow, ledger: Ledger, key: VerifyingKey) -> Option<Self> {
        log::Prepared::following(follow, key).map(|log| Self { log, ledger })
    }

    /// What it verified, under which key, and the ledger it replays to, to
    /// follow the log forward from.
    pub(crate) fn into_follow(self) -> Option<(VerifyingKey, Follow, Ledger)> {
        let ledger = self.ledger;
        self.log
            .into_follow()
            .map(|(key, follow)| (key, follow, ledger))
    }
}

/// The ledger verified under its [`Lock`], before the log's mark is updated or
/// its tail is mended. Its caller can check any anchors and save its anchor
/// copy under the same lock, then [`Opening::finish`] commits, lets the lock
/// go and applies any tail ops appended since [`Store::prepare`].
pub struct Opening {
    log: log::Opening,
    ledger: Option<Ledger>,
}

impl Opening {
    /// The writer lock held while opening.
    pub fn lock(&self) -> &Lock {
        self.log.lock()
    }

    /// Whether the verified log holds `anchor`.
    pub fn check(&self, anchor: Anchor) -> Result<(), LogError> {
        self.log.check(anchor)
    }

    /// Commits the open log, lets the writer lock go, and returns the store
    /// with any tail ops replayed.
    pub fn finish(self) -> Result<Store, StoreError> {
        let (log, ops) = self.log.finish()?;
        let ledger = match self.ledger {
            Some(mut ledger) => {
                for op in &ops {
                    ledger
                        .check(&op.op.body)
                        .map_err(|e| StoreError::Replay(op.id, e))?;
                    ledger.apply(op);
                }
                ledger
            }
            None => Ledger::replay(&ops).map_err(|(id, e)| StoreError::Replay(id, e))?,
        };
        Ok(Store {
            log,
            ledger,
            broken: None,
            overtaken: HashSet::new(),
        })
    }
}

impl Store {
    /// What this store read, verified and wrote, and the ledger it replays
    /// to, in step, to follow the log forward from; and the key that
    /// verified it. `None` once they may not be in step: an op another writer
    /// appended didn't apply, or an append failed partway.
    pub(crate) fn into_follow(self) -> Option<(VerifyingKey, Follow, Ledger)> {
        if self.broken.is_some() {
            return None;
        }
        let key = self.log.verifying_key();
        Follow::from_log(self.log).map(|follow| (key, follow, self.ledger))
    }

    /// Fails its next append partway, as a full disk would.
    #[cfg(test)]
    pub(crate) fn fail_next_write(&mut self) {
        self.log.fail_next_write();
    }

    /// Reads, verifies and replays every complete line currently in the log at
    /// `dir` without taking the writer lock.
    pub fn prepare(dir: &Path, key: SigningKey) -> Result<Prepared, StoreError> {
        let mut log = OpLog::prepare(dir, key)?;
        let ops = log.take_ops();
        let ledger = Ledger::replay(&ops).map_err(|(id, e)| StoreError::Replay(id, e))?;
        Ok(Prepared { log, ledger })
    }

    /// Opens the ledger in `lock`'s directory under `lock`, reusing `prepared`
    /// when the log hasn't changed behind its prepared offset. Nothing on disk
    /// changes until [`Opening::finish`].
    pub fn open_prepared(
        prepared: Option<Prepared>,
        lock: Lock,
        key: SigningKey,
    ) -> Result<Opening, StoreError> {
        let (log_prepared, ledger) = match prepared {
            Some(p) => (Some(p.log), Some(p.ledger)),
            None => (None, None),
        };
        let log = OpLog::open_prepared(log_prepared, lock, key)?;
        let ledger = log.reused_prefix().then_some(ledger).flatten();
        Ok(Opening { log, ledger })
    }
}
