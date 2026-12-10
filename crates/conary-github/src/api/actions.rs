//! [`Actions`] on the REST API: a job, a run's artifacts, an
//! artifact's zip, and the keys GitHub signs its Actions OIDC tokens with,
//! kept for the process as long as GitHub says they may be ([`Jwks`]).

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::{Api, ApiError, PER_PAGE, Page, header, paged, parse, read, status_error, unreachable};
use crate::attest::{Actions, Artifact, Job, KEYS, Key};

#[derive(Deserialize)]
struct Artifacts {
    artifacts: Vec<Artifact>,
}

#[derive(Deserialize)]
struct Keys {
    keys: Vec<Key>,
}

impl Actions for Api {
    fn job(&self, repo: &str, job: u64) -> Result<Option<Job>, ApiError> {
        self.get_found(&format!("/repos/{repo}/actions/jobs/{job}"))
    }

    fn artifacts(&self, repo: &str, run: u64) -> Result<Vec<Artifact>, ApiError> {
        paged(
            &format!("run {run}'s artifacts"),
            self.read_for,
            |page, left| {
                let got: Artifacts = self.get_within(
                    &format!("/repos/{repo}/actions/runs/{run}/artifacts?per_page=100&page={page}"),
                    left,
                )?;
                let more = got.artifacts.len() == PER_PAGE;
                Ok(Page {
                    items: got.artifacts,
                    more,
                })
            },
        )
    }

    /// GitHub answers with a redirect to the zip, a minute's signed URL on
    /// its storage, which the token isn't sent to.
    fn artifact(&self, repo: &str, id: u64) -> Result<Vec<u8>, ApiError> {
        let path = format!("/repos/{repo}/actions/artifacts/{id}/zip");
        let url = format!("{}{path}", self.base);
        let mut response = self
            .agent
            .get(&url)
            .header("Authorization", &self.authorization(&path)?)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .call()
            .map_err(|e| unreachable(&url, e))?;
        if !response.status().is_success() {
            return Err(self.failed(&url, &mut response));
        }
        read(&url, &mut response)
    }

    /// As [`JWKS`] keeps them, the process's every API alike.
    fn keys(&self) -> Result<Vec<Key>, ApiError> {
        JWKS.keys(Instant::now(), || self.published(KEYS))
    }

    fn fresh_keys(&self) -> Result<Vec<Key>, ApiError> {
        JWKS.fresh(Instant::now(), || self.published(KEYS))
    }
}

impl Api {
    /// The keys at `url` as GitHub publishes them, and how long it says
    /// they may be kept. Public, so asked for with no token.
    pub(super) fn published(&self, url: &str) -> Result<Published, ApiError> {
        let mut response = self
            .agent
            .get(url)
            .call()
            .map_err(|e| unreachable(url, e))?;
        if !response.status().is_success() {
            // Public, asked with no token: its refusal is no token's limit.
            return Err(status_error(url, &mut response));
        }
        let max_age = max_age(header(&response, "cache-control"));
        Ok(Published {
            keys: parse::<Keys>(url, &read(url, &mut response)?)?.keys,
            max_age,
        })
    }
}

/// The keys GitHub published, and how long it said they may be kept.
pub(super) struct Published {
    pub(super) keys: Vec<Key>,
    pub(super) max_age: Duration,
}

/// The longest keys are kept, whatever GitHub says: what it says today.
pub(super) const MOST: Duration = Duration::from_secs(3600);

/// How soon keys asked afresh may be asked afresh again: a token naming a
/// key GitHub doesn't publish costs one ask of GitHub in this long, however
/// many checks read it.
pub(super) const FRESH_EVERY: Duration = Duration::from_secs(60);

/// How long a response's `Cache-Control` lets it be kept: its `max-age`,
/// up to [`MOST`], or not at all when it says `no-store` or `no-cache` or
/// names no age.
pub(super) fn max_age(cache_control: Option<&str>) -> Duration {
    let mut age = None;
    for directive in cache_control.unwrap_or_default().split(',') {
        let directive = directive.trim().to_ascii_lowercase();
        if directive == "no-store" || directive == "no-cache" {
            return Duration::ZERO;
        }
        if let Some(secs) = directive.strip_prefix("max-age=") {
            age = secs.trim_matches('"').parse().ok();
        }
    }
    age.map_or(Duration::ZERO, |secs| Duration::from_secs(secs).min(MOST))
}

/// The keys GitHub signs its Actions OIDC tokens with, kept for the whole
/// process (each pass makes its own [`Api`]): from when they're asked
/// until GitHub's `max-age` runs out, and asked again after. Only keys
/// GitHub published are kept, never an error, and keys past their age are
/// never given, not even when asking again fails.
pub(super) struct Jwks {
    kept: Mutex<Option<Kept>>,
}

struct Kept {
    keys: Vec<Key>,
    asked: Instant,
    until: Instant,
}

/// The process's keys.
static JWKS: Jwks = Jwks::new();

impl Jwks {
    pub(super) const fn new() -> Self {
        Self {
            kept: Mutex::new(None),
        }
    }

    /// The keys at `now`: those kept while they may be, or asked by `ask`.
    pub(super) fn keys(
        &self,
        now: Instant,
        ask: impl FnOnce() -> Result<Published, ApiError>,
    ) -> Result<Vec<Key>, ApiError> {
        if let Some(kept) = self.kept().as_ref().filter(|k| now < k.until) {
            return Ok(kept.keys.clone());
        }
        self.ask(now, ask)
    }

    /// The keys asked by `ask` at `now`, kept ones or not, unless they were
    /// asked less than [`FRESH_EVERY`] ago and may still be kept: then
    /// they're as fresh as GitHub's are.
    pub(super) fn fresh(
        &self,
        now: Instant,
        ask: impl FnOnce() -> Result<Published, ApiError>,
    ) -> Result<Vec<Key>, ApiError> {
        let recent = |k: &&Kept| now < k.until && now.duration_since(k.asked) < FRESH_EVERY;
        if let Some(kept) = self.kept().as_ref().filter(recent) {
            return Ok(kept.keys.clone());
        }
        self.ask(now, ask)
    }

    /// Asks for the keys, outside the lock: a slow GitHub holds up no
    /// other check meanwhile. Keys asked later than these are kept over
    /// them.
    fn ask(
        &self,
        now: Instant,
        ask: impl FnOnce() -> Result<Published, ApiError>,
    ) -> Result<Vec<Key>, ApiError> {
        let published = ask()?;
        let mut kept = self.kept();
        if kept.as_ref().is_none_or(|k| k.asked <= now) {
            *kept = Some(Kept {
                keys: published.keys.clone(),
                asked: now,
                until: now + published.max_age,
            });
        }
        Ok(published.keys)
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, Option<Kept>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
