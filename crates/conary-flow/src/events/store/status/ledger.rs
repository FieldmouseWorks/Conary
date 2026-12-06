//! Where unified status read the ledger's facts from and, when it read them
//! from nowhere, why: `ledger-index.db` and `conaryd`'s socket each say.

use std::fmt;

use conary_core::index::{IndexError, Unopened};
use serde::Serialize;

/// Where ledger facts (class, raises, train seat/candidate/held-out) were
/// read from. It is two fields of the status: `ledger_source`, and
/// `ledger_unavailable` beside it only when that is `"unavailable"`, so the
/// reason can't be there without the source being unavailable, nor missing
/// when it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "ledger_source",
    content = "ledger_unavailable",
    rename_all = "snake_case"
)]
pub enum LedgerSource {
    /// `ledger-index.db`, read-only.
    Index,
    /// `conaryd`'s socket, which answered an ask: `"result": null` (no such
    /// change) included.
    Socket,
    /// Neither, and why not, for each.
    Unavailable(LedgerUnavailable),
}

/// Why neither `ledger-index.db` nor `conaryd` gave status the ledger's
/// facts. Neither is fatal: status still answers from `flow.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LedgerUnavailable {
    pub index: IndexUnavailable,
    pub socket: SocketUnavailable,
}

/// Why `ledger-index.db` wasn't read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexUnavailable {
    /// No `ledger-index.db` in the index directory.
    Absent,
    /// One not ready to read: not a regular file (a symlink, say), a schema
    /// other than this build's, or a build `conaryd` hasn't finished.
    NotReady,
    /// One that failed to open or read, and what failed.
    Error(String),
}

/// Why `conaryd`'s socket answered no ask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SocketUnavailable {
    /// No `--socket` or `CONARY_SOCKET` was given.
    NotGiven,
    /// One was given, but no PR needed asking it: none has a record in
    /// `flow.db` (or the one asked for has none).
    NotAsked,
    /// No daemon took the connection: nothing at the path, or nothing
    /// listening on it (`ECONNREFUSED`, a socket file a daemon left behind).
    Unreachable,
    /// `conaryd` turned the connection away: its backlog of connections
    /// waiting to be taken was full, or it answered with a refusal (it is
    /// serving all the connections it takes).
    Refused,
    /// An ask had no reply within its budget ([`super::SOCKET_BUDGET`]).
    TimedOut,
    /// Anything else, and what: the error `conaryd` answered with, a reply
    /// that doesn't read, or the connection failing or closing unanswered.
    Error(String),
}

/// Why one read from the ledger failed after the source itself was opened or
/// answered an earlier ask. Reuses [`IndexUnavailable`] and
/// [`SocketUnavailable`] so a partial read failure speaks the same vocabulary
/// as [`LedgerUnavailable`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerUnread {
    Index(IndexUnavailable),
    Socket(SocketUnavailable),
}

impl From<IndexError> for IndexUnavailable {
    fn from(e: IndexError) -> Self {
        Self::Error(e.to_string())
    }
}

impl From<Unopened> for IndexUnavailable {
    fn from(why: Unopened) -> Self {
        match why {
            Unopened::Absent => Self::Absent,
            Unopened::NotReady => Self::NotReady,
            Unopened::Failed(e) => Self::from(e),
        }
    }
}

impl From<IndexError> for LedgerUnread {
    fn from(e: IndexError) -> Self {
        Self::Index(e.into())
    }
}

impl From<SocketUnavailable> for LedgerUnread {
    fn from(why: SocketUnavailable) -> Self {
        Self::Socket(why)
    }
}

/// The `--human` line's words: the JSON's, a reason's message after a colon.
impl fmt::Display for LedgerSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Index => f.write_str("index"),
            Self::Socket => f.write_str("socket"),
            Self::Unavailable(why) => write!(f, "unavailable ({why})"),
        }
    }
}

impl fmt::Display for LedgerUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "index {}; socket {}", self.index, self.socket)
    }
}

impl fmt::Display for LedgerUnread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Index(why) => write!(f, "index {why}"),
            Self::Socket(why) => write!(f, "socket {why}"),
        }
    }
}

impl fmt::Display for IndexUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Absent => f.write_str("absent"),
            Self::NotReady => f.write_str("not ready"),
            Self::Error(e) => write!(f, "error: {e}"),
        }
    }
}

impl fmt::Display for SocketUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotGiven => f.write_str("not given"),
            Self::NotAsked => f.write_str("not asked"),
            Self::Unreachable => f.write_str("unreachable"),
            Self::Refused => f.write_str("refused"),
            Self::TimedOut => f.write_str("timed out"),
            Self::Error(e) => write!(f, "error: {e}"),
        }
    }
}

#[cfg(test)]
mod tests;
