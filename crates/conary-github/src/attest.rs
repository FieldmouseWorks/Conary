//! Attestation ([`conary_flow::attest`], re-exported here), and asking
//! GitHub for a signing job's OIDC token ([`make::token`]).

pub use conary_flow::attest::*;

pub mod make;
