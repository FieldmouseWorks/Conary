//! Machine-configured attestation trust options shared across `cn` writer
//! subcommands (`docs/ci-attestation.md`).

use std::path::PathBuf;

use clap::Args;

use conary_github::attest::{Signer, Trust, service::Producers};

use crate::Result;

#[derive(Args, Clone, Debug, Default)]
pub(crate) struct TrustArgs {
    /// Workflows whose jobs may sign CI attestations, as
    /// `owner/repo/.github/workflows/FILE`. Repeat `--signer-workflow` or pass
    /// a comma-separated list.
    #[arg(
        long = "signer-workflow",
        env = "CONARY_SIGNER_WORKFLOWS",
        value_name = "OWNER/REPO/PATH",
        value_delimiter = ','
    )]
    pub(crate) signers: Vec<Signer>,
    /// Prefix of single-use self-hosted runner names started fresh for one
    /// job. Without it, only GitHub-hosted runners count for CI attestations.
    #[arg(
        long = "fresh-runners",
        env = "CONARY_FRESH_RUNNERS",
        value_name = "PREFIX",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    pub(crate) fresh: Option<String>,
    /// Path to a JSON file listing trusted Ed25519 service producer keys.
    #[arg(
        long = "producer-keys",
        env = "CONARY_PRODUCER_KEYS",
        value_name = "PATH"
    )]
    pub(crate) producer_keys: Option<PathBuf>,
}

/// Builds ledger-ingest [`Trust`] from CLI flags and environment variables.
/// Returns `Ok(None)` when neither signer workflows nor producer keys are
/// configured; fails closed when `--producer-keys` is set and cannot be loaded.
pub(crate) fn build_trust(args: &TrustArgs) -> Result<Option<Trust>> {
    if args.fresh.as_deref().is_some_and(|f| f.trim().is_empty()) {
        return Err("CONARY_FRESH_RUNNERS must not be blank".into());
    }
    let producers = match args.producer_keys.as_deref() {
        Some(path) => Producers::load(path)?,
        None => Producers::default(),
    };
    if args.signers.is_empty() && args.producer_keys.is_none() {
        return Ok(None);
    }
    Ok(Some(Trust {
        signers: args.signers.clone(),
        fresh: args.fresh.clone(),
        producers,
    }))
}
