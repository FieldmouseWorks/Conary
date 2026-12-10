//! Conary's core model, as burrow's `docs/CANON.md` describes it. All of
//! Conary's logic lives in this crate; conaryd, the MCP server and the `cn`
//! CLI are thin layers over it.

pub mod git;
pub mod group;
pub mod id;
pub mod index;
pub mod kept;
pub mod layout;
pub mod ledger;
pub mod leftover;
pub mod lessons;
pub mod log;
pub mod mcp;
pub mod names;
pub mod notes;
pub mod op;
pub mod plugin;
pub mod policy;
pub mod private;
pub mod reader;
pub mod rpc;
pub mod store;
pub mod watch;
pub mod why;

pub use id::{CandidateId, ChangeId, CommitId, OpId, ParseIdError, RevisionId, TreeId};
pub use index::LedgerIndex;
pub use kept::Kept;
pub use ledger::{CandidateLookup, Ledger};
pub use policy::{Class, Policy};
pub use store::Store;
