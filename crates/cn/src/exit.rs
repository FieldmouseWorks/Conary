//! What `cn`'s exit status says of a failure: that GitHub couldn't be
//! asked just now, or that what was asked was refused before anything was
//! done. Every other failure exits 1.

use std::error::Error;
use std::process::ExitCode;

use conary_github::cache;
use conary_github::events::store::FlowDbError;
use conary_github::undo::Stopped;

use crate::{Unnamed, attest, sync};

/// The exit status when GitHub couldn't be asked just now (its rate limit,
/// its own errors, the network), BSD's EX_TEMPFAIL: running it again later
/// is the whole fix, so a caller can book that instead of calling it a
/// failure.
const UNAVAILABLE: u8 = 75;

/// The exit status when the ledger refused what was asked (no such change,
/// one that hasn't landed, a session that landed nothing), BSD's
/// EX_DATAERR: nothing was done, and running it again refuses again until
/// the ledger changes. Every other failure may have stopped partway.
const REFUSED: u8 = 65;

/// The exit status for `e`.
pub(crate) fn status(e: &(dyn Error + 'static)) -> ExitCode {
    if unavailable(e) {
        ExitCode::from(UNAVAILABLE)
    } else if refused(e) {
        ExitCode::from(REFUSED)
    } else {
        ExitCode::FAILURE
    }
}

/// Whether what was asked was refused, before anything was done: by the
/// ledger, the cache or the flow's database.
pub(crate) fn refused(e: &(dyn Error + 'static)) -> bool {
    e.downcast_ref::<Stopped>().is_some_and(Stopped::refused)
        || e.is::<Unnamed>()
        || e.is::<attest::Refused>()
        || e.downcast_ref::<cache::CacheError>()
            .is_some_and(cache::CacheError::refused)
        || e.downcast_ref::<FlowDbError>()
            .is_some_and(FlowDbError::refused)
}

/// Whether the error comes down to GitHub being unavailable: for a sync,
/// whether it was for every repository it didn't sync.
pub(crate) fn unavailable(e: &(dyn Error + 'static)) -> bool {
    match e.downcast_ref::<sync::Unsynced>() {
        Some(unsynced) => unsynced.unavailable(),
        None => conary_github::api::unavailable(e),
    }
}
