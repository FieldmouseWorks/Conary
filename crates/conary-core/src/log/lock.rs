use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use super::{LOCK_FILE, LogError};

/// The ledger's writer lock, on the lock file in its directory: one writer
/// at a time, until it's dropped. A writer takes it before it reads what it
/// checks the log against, so neither can change under it.
pub struct Lock {
    pub(super) dir: PathBuf,
    pub(super) file: File,
}

/// The longest a writer waits for another to let go of the ledger's lock.
/// The longest hold is a landing's: a few of GitHub's reads and its merge,
/// each given a minute at most, under one hold. Past this, the holder is
/// stuck rather than slow, and every other writer would queue behind it.
pub const LOCK_WAIT: Duration = Duration::from_secs(15 * 60);

impl Drop for Lock {
    /// Lets the lock go here, not when the file's last copy closes: a child
    /// another thread forks keeps a copy until it execs, and would hold the
    /// lock past this writer's end.
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct LockKey {
    dev: u64,
    ino: u64,
}

#[cfg(not(unix))]
type LockKey = PathBuf;

fn lock_key(file: &File, lock_path: &Path) -> io::Result<LockKey> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = lock_path;
        let meta = file.metadata()?;
        Ok(LockKey {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(lock_path.to_owned())
    }
}

type WaitOutcome = Option<(io::ErrorKind, String)>;

struct Waiter {
    done: Mutex<Option<WaitOutcome>>,
    ready: Condvar,
}

static WAITERS: OnceLock<Mutex<HashMap<LockKey, Arc<Waiter>>>> = OnceLock::new();

struct ClearOnDrop<'a> {
    key: LockKey,
    waiter: &'a Arc<Waiter>,
    outcome: WaitOutcome,
}

impl Drop for ClearOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(map) = WAITERS.get() {
            let mut guard = map.lock().unwrap_or_else(PoisonError::into_inner);
            if guard
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, self.waiter))
            {
                guard.remove(&self.key);
            }
        }
        *self
            .waiter
            .done
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(self.outcome.take());
        self.waiter.ready.notify_all();
    }
}

/// Returns the single active kernel-blocking waiter for `key`, spawning one
/// `"ledger-lock"` thread only if none is currently running for that lock.
fn waiter_for(key: LockKey, file: File) -> io::Result<Arc<Waiter>> {
    let map = WAITERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = guard.get(&key) {
        drop(file);
        return Ok(Arc::clone(existing));
    }
    let waiter = Arc::new(Waiter {
        done: Mutex::new(None),
        ready: Condvar::new(),
    });
    let bg = Arc::clone(&waiter);
    std::thread::Builder::new()
        .name("ledger-lock".into())
        .spawn(move || {
            let mut clear = ClearOnDrop {
                key,
                waiter: &bg,
                outcome: Some((io::ErrorKind::Other, "lock waiter terminated".into())),
            };
            let result = file.lock();
            if result.is_ok() {
                let _ = file.unlock();
            }
            // Close the waiter's descriptor before notifying callers or freeing the key.
            drop(file);
            clear.outcome = result.err().map(|e| (e.kind(), e.to_string()));
        })?;
    guard.insert(key, Arc::clone(&waiter));
    Ok(waiter)
}

impl Lock {
    /// Makes `dir` if it isn't there yet, and waits for any other writer,
    /// for [`LOCK_WAIT`] at most.
    /// Then it sweeps the ledger's own temporaries [`super::replace`] or
    /// [`super::create_key`] left in it, stopped before its rename or link
    /// ([`crate::leftover`]): by age, as the key and its public half are put
    /// in place without the lock.
    pub fn take(dir: &Path) -> Result<Self, LogError> {
        super::publish_dir(dir)?;
        let lock = Self::again(dir)?;
        // Only upkeep: one that can't be swept stays.
        crate::leftover::sweep(dir, super::is_replacement, crate::leftover::STALE);
        Ok(lock)
    }

    /// Waits for any other writer, for [`LOCK_WAIT`] at most, in a directory
    /// the lock was taken in before: each [`super::OpLog::writer`] takes it this
    /// way, without syncing the directories on the way down again.
    pub(super) fn again(dir: &Path) -> Result<Self, LogError> {
        Self::within(dir, LOCK_WAIT)
    }

    /// [`Self::again`], waiting no longer than `wait` for another writer to
    /// let go: [`LogError::Busy`] then. A free lock is taken at once, here.
    /// A held one uses at most one kernel-blocking waiter thread per lock
    /// inode across all callers so timed-out waits never accumulate threads
    /// or open file descriptors.
    pub(super) fn within(dir: &Path, wait: Duration) -> Result<Self, LogError> {
        let started = Instant::now();
        let lock_path = dir.join(LOCK_FILE);
        loop {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)?;
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Self {
                        dir: dir.to_owned(),
                        file,
                    });
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
            let elapsed = started.elapsed();
            if wait.checked_sub(elapsed).filter(|r| !r.is_zero()).is_none() {
                drop(file);
                return Err(LogError::Busy(elapsed));
            }
            let key = lock_key(&file, &lock_path)?;
            let waiter = waiter_for(key, file)?;
            let mut done = waiter.done.lock().unwrap_or_else(PoisonError::into_inner);
            while done.is_none() {
                let elapsed = started.elapsed();
                let Some(remaining) = wait.checked_sub(elapsed).filter(|r| !r.is_zero()) else {
                    return Err(LogError::Busy(elapsed));
                };
                let (next, _) = waiter
                    .ready
                    .wait_timeout(done, remaining)
                    .unwrap_or_else(PoisonError::into_inner);
                done = next;
            }
            if let Some((kind, msg)) = done.as_ref().expect("waiter finished") {
                return Err(io::Error::new(*kind, msg.clone()).into());
            }
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}
