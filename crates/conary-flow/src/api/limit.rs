//! GitHub's rate limits: how long it asked to be left alone, and the stop an
//! API serving one pass makes at the first limit it meets. Reading the wait
//! from an answer's headers is conary-github's.

use std::sync::Mutex;

use super::{ApiCause, ApiError};

/// The longest wait for a rate limit honoured, in seconds: an hour. The
/// primary limit's window is an hour, so its reset is never further off, and
/// a secondary limit asks for a minute or so. A longer one, garbled or
/// GitHub's, isn't trusted to hold every repository on the token: cut to
/// this, it costs one call an hour into the limit, which answers with its
/// wait again.
pub const MAX_WAIT: u64 = 60 * 60;

/// The wait for a rate limit GitHub names no wait for, in seconds: its
/// rate-limit guidance asks for at least a minute then, and asking on into
/// a limit can get an integration banned.
pub const UNSAID_WAIT: u64 = 60;

/// `limit`, a rate limit, holding for the wait GitHub `asked` for, or
/// [`UNSAID_WAIT`] when it named none.
pub fn holding(limit: ApiError, asked: Option<u64>) -> ApiError {
    limit.waiting(asked.unwrap_or(UNSAID_WAIT))
}

/// Whether `e`, or anything it wraps, is GitHub's rate limit: the first
/// such error, with the wait it carries.
pub fn limit<'a>(e: &'a (dyn std::error::Error + 'static)) -> Option<&'a ApiError> {
    std::iter::successors(Some(e), |e| e.source())
        .filter_map(|e| e.downcast_ref::<ApiError>())
        .find(|a| a.limited())
}

/// The first rate limit an API serving one pass met. Every call after it
/// fails unasked with it, so the pass asks GitHub nothing more and stops.
#[derive(Default)]
pub struct Stop(Mutex<Option<Met>>);

struct Met {
    cause: ApiCause,
    retry_after: Option<u64>,
}

impl Stop {
    /// Keeps `error` if it's a rate limit and the first one met.
    pub fn meet(&self, error: &ApiError) {
        if !error.limited() {
            return;
        }
        let mut met = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if met.is_none() {
            *met = Some(Met {
                cause: error.cause().cloned().expect("a limit has its cause"),
                retry_after: error.retry_after(),
            });
        }
    }

    /// Forgets the limit met, as a new pass's API has met none.
    #[cfg(test)]
    pub(crate) fn forget(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The rate limit met, as the error a later call fails with: its cause,
    /// and the wait GitHub gave as it was met.
    pub fn met(&self) -> Option<ApiError> {
        let met = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Met { cause, retry_after } = met.as_ref()?;
        let asked = match retry_after {
            Some(seconds) => format!(", GitHub asking to be left alone {seconds}s"),
            None => String::new(),
        };
        let error = ApiError::unavailable(
            cause.clone(),
            format!("not asked: this pass met GitHub's rate limit ({cause}{asked})"),
        );
        Some(match retry_after {
            Some(seconds) => error.waiting(*seconds),
            None => error,
        })
    }
}
