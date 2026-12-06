//! Making an attestation, as a signing job does (`docs/ci-attestation.md`):
//! what it signs is conary-flow's ([`conary_flow::attest::make`],
//! re-exported here); asking GitHub for the job's OIDC token, with the
//! audience that names the statement's digest, is this module's own.

use std::time::Duration;

use ureq::tls::{RootCerts, TlsConfig};

pub use conary_flow::attest::make::*;

use crate::api::{ApiError, passing_status, read, unreachable};

/// Where a job asks GitHub for its OIDC token, as GitHub Actions gives it to
/// a job granted `id-token: write`: the URL and the bearer token that asks.
/// The bearer is a credential: it's sent, never shown.
pub struct Request<'a> {
    pub url: &'a str,
    pub bearer: &'a str,
}

#[derive(serde::Deserialize)]
struct Answer {
    value: String,
}

/// How many times a token is asked for before GitHub's answer stands: its
/// token service answers a 503 now and then.
const TRIES: u32 = 5;

/// The job's OIDC token for `statement`, asked with the audience that names
/// its digest, and again after a wait each time GitHub says try later.
pub fn token(request: &Request, statement: &str) -> Result<String, ApiError> {
    token_waiting(request, statement, Duration::from_secs(1))
}

fn token_waiting(request: &Request, statement: &str, first: Duration) -> Result<String, ApiError> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .proxy(ureq::Proxy::try_from_env())
            .tls_config(
                TlsConfig::builder()
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            .user_agent("conary")
            .http_status_as_error(false)
            .build(),
    );
    // Nothing in the audience needs escaping in a URL.
    let url = format!("{}&audience={}", request.url, audience(statement));
    let mut wait = first;
    let mut tries = 1;
    loop {
        let got = agent
            .get(&url)
            .header("Authorization", &format!("bearer {}", request.bearer))
            .call()
            .map_err(|e| unreachable(request.url, e))
            .and_then(|mut answer| {
                let status = answer.status().as_u16();
                if status == 200 {
                    // Cut off while it's read is the network, asked again;
                    // a whole answer that isn't a token stays wrong.
                    let body = read(request.url, &mut answer)?;
                    let read: Answer = serde_json::from_slice(&body)
                        .map_err(|e| ApiError::new(format!("its OIDC token doesn't read: {e}")))?;
                    return Ok(read.value);
                }
                let what = format!("asking for its OIDC token: HTTP {status}");
                let cause = crate::api::ApiCause::HttpStatus(status);
                Err(if passing_status(status) {
                    ApiError::unavailable(cause, what)
                } else {
                    ApiError::new(what).with_cause(cause)
                })
            });
        match got {
            Err(e) if e.unavailable && tries < TRIES => {
                std::thread::sleep(wait);
                wait *= 2;
                tries += 1;
            }
            got => return got,
        }
    }
}

#[cfg(test)]
mod tests;
