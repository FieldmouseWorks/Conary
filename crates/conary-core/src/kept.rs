//! The ledger a daemon keeps between its passes: one copy for all of them,
//! whatever repository each is of, read forward from where the last pass
//! left it rather than whole again (FieldmouseWorks/Conary#699).
//!
//! What it keeps is a checkpoint, never a store: what was verified of the
//! log ([`log::Follow`]), the ledger it replays to, in step, and the key
//! that verified it. Every pass proves it still the log's before trusting
//! it: the log is the same file, no shorter, and its first bytes hash as
//! verified. Anything else, and any check of the forward read that fails,
//! reads the log whole again, and that read decides. A pass that only reads
//! does this without the writer lock ([`Kept::read`]); one that writes opens
//! its store from the checkpoint ([`Kept::prepare`]), and the store proves
//! it again under the lock and reads on to the log's end there
//! ([`Store::open_prepared`]). So every op appended since is verified,
//! chain and signature, and no pass decides on a ledger older than a whole
//! read would give it.
//!
//! A pass takes the checkpoint for as long as it runs and gives it back
//! after ([`Lease`], [`Kept::keep`], [`Kept::give_back`]): a pass that runs beside it, of another
//! repository, finds none and reads the log whole, as every pass did before.
//! The one given back with the most ops is kept; one that may not be in step
//! (a pass that panicked, a forward read that failed partway, a store that
//! met an op that doesn't apply or whose append failed) is dropped.

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use ed25519_dalek::{SigningKey, VerifyingKey};

use crate::ledger::Ledger;
use crate::log;
use crate::reader::{self, ReadError};
use crate::store::{Prepared, Store};

/// The ledger at a directory, kept between passes.
pub struct Kept {
    dir: PathBuf,
    held: Mutex<Option<Checkpoint>>,
}

/// What was verified of the log, under which key, and the ledger it
/// replays to.
struct Checkpoint {
    key: VerifyingKey,
    follow: log::Follow,
    ledger: Ledger,
}

/// The ledger as a pass that only reads it found it: given back to what it
/// was kept in once the pass is done with it.
pub struct Lease<'a> {
    kept: &'a Kept,
    held: Option<Checkpoint>,
}

impl Deref for Lease<'_> {
    type Target = Ledger;

    fn deref(&self) -> &Ledger {
        &self.held.as_ref().expect("held until dropped").ledger
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        // A pass that panicked may have left it anyhow.
        if let Some(held) = self.held.take()
            && !std::thread::panicking()
        {
            self.kept.put(held);
        }
    }
}

impl Kept {
    /// Nothing kept yet of the ledger at `dir`: its first pass reads it
    /// whole.
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            held: Mutex::new(None),
        }
    }

    /// The ledger's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The ledger as the log holds it now, verified against `key` and the
    /// anchor beside it as [`reader::read`] verifies it, for a pass that
    /// only reads it: read forward from the checkpoint, or whole.
    pub fn read(&self, key: &VerifyingKey) -> Result<Lease<'_>, ReadError> {
        let forward = self.take(key).and_then(|mut held| {
            let Checkpoint { follow, ledger, .. } = &mut held;
            matches!(reader::forward(&self.dir, key, follow, || ledger), Ok(true)).then_some(held)
        });
        let held = match forward {
            Some(held) => held,
            None => {
                let (follow, ledger) = reader::whole(&self.dir, key)?;
                Checkpoint {
                    key: *key,
                    follow,
                    ledger,
                }
            }
        };
        Ok(Lease {
            kept: self,
            held: Some(held),
        })
    }

    /// The ledger verified and replayed so far, for a pass that writes to
    /// open its store from under the writer lock ([`Store::open_prepared`]):
    /// the checkpoint, or the log read whole when there's none to read on
    /// from. `None` when that read fails, which the locked open, reading
    /// the log again, then decides. Give the store back after
    /// ([`Kept::keep`]).
    pub fn prepare(&self, key: &SigningKey) -> Option<Prepared> {
        let verifying = key.verifying_key();
        self.take(&verifying)
            .and_then(|held| Prepared::following(held.follow, held.ledger, verifying))
            .or_else(|| Store::prepare(&self.dir, key.clone()).ok())
    }

    /// Keeps what `store` read, verified and wrote for the next pass, while
    /// it's in step with its ledger.
    pub fn keep(&self, store: Store) {
        if store.dir() == self.dir {
            self.give(store.into_follow());
        }
    }

    /// Keeps what [`Kept::prepare`] gave a pass that didn't open its store
    /// with it, such as one whose read of the anchor on GitHub failed.
    pub fn give_back(&self, prepared: Prepared) {
        self.give(prepared.into_follow());
    }

    /// The checkpoint, if there's one verified under `key`, taken for one
    /// pass. One verified under another key is dropped: what it verified
    /// isn't this key's to vouch for.
    fn take(&self, key: &VerifyingKey) -> Option<Checkpoint> {
        let held = self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        held.filter(|held| held.key == *key)
    }

    /// Keeps what was verified, if it's still in step with its ledger.
    fn give(&self, held: Option<(VerifyingKey, log::Follow, Ledger)>) {
        let Some((key, follow, ledger)) = held else {
            return;
        };
        self.put(Checkpoint {
            key,
            follow,
            ledger,
        });
    }

    /// Keeps `held` unless what's kept holds more ops.
    fn put(&self, held: Checkpoint) {
        let mut kept = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if kept
            .as_ref()
            .is_none_or(|kept| kept.follow.ops() <= held.follow.ops())
        {
            *kept = Some(held);
        }
    }
}

#[cfg(test)]
mod tests;
