//! Conary's landing flow, merge train, undo and attestation: reading pull
//! requests, their checks and reviews, recording them in the ledger, and
//! deciding what lands. All it writes on GitHub is the ledger's anchor, each
//! repository's notes, the train's candidates on their own branches, and
//! undo's reverts, each on its own branch and PR.
//!
//! It reaches GitHub only through traits: [`api::Source`], [`flow::Read`],
//! [`flow::Write`], [`train::Forge`], [`branches::Branches`],
//! [`undo::Reverts`], [`anchor::Anchors`], [`notes::Notes`] and
//! [`attest::Actions`], with [`events::Connect`] to open them for a pass.
//! conary-github implements them over GitHub's REST API, and the in-memory
//! simulator in tests: this crate has no HTTP client.

pub mod account;
pub mod anchor;
pub mod api;
pub mod attest;
pub mod branches;
pub mod cache;
pub mod class;
pub mod events;
pub mod flow;
pub mod ingest;
pub mod notes;
pub mod reuse;
#[cfg(test)]
pub(crate) mod sim;
pub mod train;
pub mod undo;

pub use api::{ApiError, Source};
pub use cache::{Cache, Etags};
pub use conary_core::layout;
pub use ingest::{Config, IngestError, Ingested, Synced};
