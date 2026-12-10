//! Reads asked on condition: GitHub's answer kept with its ETag (the
//! [`crate::Etags`] an API is given), sent back as `If-None-Match`, and the kept
//! body used only when GitHub answers 304 that it's current. A
//! representation other than JSON, a comparison's diff, is kept apart from
//! its URL's JSON ([`Media::key`]), as GitHub's ETag for it is its own.
//!
//! What a commit or a comparison of two commits named by their full SHAs
//! says is fixed by them: an API keeps each such answer it reads in memory
//! ([`Immutable`]) and serves it again with no ask of GitHub, but not once
//! it has met a rate limit it stops at: a read then fails as any would.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde::de::DeserializeOwned;

use super::{Api, ApiError, parse, read, unreachable};

/// The representation a read asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Media {
    Json,
    /// A comparison as a unified diff.
    Diff,
}

impl Media {
    fn accept(self) -> &'static str {
        match self {
            Self::Json => "application/vnd.github+json",
            Self::Diff => "application/vnd.github.diff",
        }
    }

    /// What `url`'s answer as this is kept under: JSON under its URL, any
    /// other with the representation as its fragment, which no request
    /// sends.
    fn key(self, url: &str) -> String {
        match self {
            Self::Json => url.to_owned(),
            Self::Diff => format!("{url}#diff"),
        }
    }
}

impl Api {
    /// A read, asked on condition when its answer is kept: on GitHub's 304
    /// the kept body is the answer, and one that doesn't parse is a miss,
    /// asked for again with no condition.
    pub(super) fn get_found_within<T: DeserializeOwned>(
        &self,
        path: &str,
        left: Duration,
    ) -> Result<Option<T>, ApiError> {
        let url = format!("{}{path}", self.base);
        self.read_found(path, left, Media::Json, |body| parse(&url, body))
    }

    /// [`Self::get_found_within`] as `media`, its answer's body made a
    /// value by `value`: a kept body it refuses is a miss, asked for again
    /// with no condition. `None` for a 404.
    pub(super) fn read_found<T>(
        &self,
        path: &str,
        left: Duration,
        media: Media,
        value: impl Fn(&[u8]) -> Result<T, ApiError>,
    ) -> Result<Option<T>, ApiError> {
        let url = format!("{}{path}", self.base);
        let key = media.key(&url);
        let immutable = immutable(path);
        if immutable && let Some(body) = self.immutable.get(&key) {
            // Kept in memory, but asked no sooner than GitHub would be.
            if let Some(limit) = self.limited() {
                return Err(limit);
            }
            if let Ok(value) = value(&body) {
                return Ok(Some(value));
            }
        }
        let read = |body: Vec<u8>| -> Result<Option<T>, ApiError> {
            let got = value(&body)?;
            if immutable {
                self.immutable.keep(key.clone(), body);
            }
            Ok(Some(got))
        };
        let start = std::time::Instant::now();
        if let Some((etag, kept)) = self.etags.as_ref().and_then(|e| e.get(&key)) {
            match self.ask(path, &url, &key, left, media, Some(&etag))? {
                Answer::Current => {
                    if let Ok(got) = read(kept) {
                        return Ok(got);
                    }
                }
                Answer::New(body) => return read(body),
                Answer::NotFound => return Ok(None),
            }
        }
        match self.ask(
            path,
            &url,
            &key,
            left.saturating_sub(start.elapsed()),
            media,
            None,
        )? {
            Answer::New(body) => read(body),
            Answer::NotFound => Ok(None),
            Answer::Current => Err(unasked(&url)),
        }
    }

    /// One GET of `url` as `media`, sending `etag` back as `If-None-Match`
    /// when given; a new answer is kept under `key`.
    fn ask(
        &self,
        path: &str,
        url: &str,
        key: &str,
        left: Duration,
        media: Media,
        etag: Option<&str>,
    ) -> Result<Answer, ApiError> {
        let mut request = self
            .agent
            .get(url)
            .header("Authorization", &self.authorization(path)?)
            .header("Accept", media.accept())
            .header("X-GitHub-Api-Version", "2022-11-28")
            .config()
            .timeout_global(self.cut(left))
            .build();
        if let Some(etag) = etag {
            request = request.header("If-None-Match", etag);
        }
        let mut response = request.call().map_err(|e| unreachable(url, e))?;
        match response.status().as_u16() {
            304 if etag.is_some() => Ok(Answer::Current),
            304 => Err(unasked(url)),
            404 => Ok(Answer::NotFound),
            200..=299 => {
                let body = read(url, &mut response)?;
                if let (Some(etags), Some(etag)) = (&self.etags, super::etag(&response)) {
                    // Only a cache: one that can't be written costs calls later.
                    _ = etags.put(key, etag, &body);
                }
                Ok(Answer::New(body))
            }
            _ => Err(self.failed(url, &mut response)),
        }
    }
}

/// GitHub's answer to a read: what's kept is current (a 304), a new body,
/// or nothing there (a 404).
enum Answer {
    Current,
    New(Vec<u8>),
    NotFound,
}

/// A 304 to a read that sent no ETag: not GitHub's answer to it.
fn unasked(url: &str) -> ApiError {
    ApiError::new(format!("{url}: 304 for nothing asked"))
}

/// Whether `path` reads what its SHAs fix: a commit, or a comparison of
/// two, each named by its full SHA (`/repos/OWNER/NAME/commits/SHA`,
/// `/repos/OWNER/NAME/compare/BASE...HEAD`, a query or none). Their
/// parents, trees, files and messages can't change; GitHub's word on a
/// commit's account and signature can, rarely, which an API that lasts one
/// pass reads once anyway. A branch's name moves, and what GitHub links to
/// a commit (its checks, statuses and PRs) changes, so none of those is.
pub(super) fn immutable(path: &str) -> bool {
    let full = |sha: &str| {
        matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    let Some(rest) = path.strip_prefix("/repos/") else {
        return false;
    };
    let rest = rest.split_once('?').map_or(rest, |(path, _)| path);
    match rest.split('/').collect::<Vec<_>>().as_slice() {
        [owner, name, "commits", sha] => !owner.is_empty() && !name.is_empty() && full(sha),
        [owner, name, "compare", range] => {
            !owner.is_empty()
                && !name.is_empty()
                && range
                    .split_once("...")
                    .is_some_and(|(base, head)| full(base) && full(head))
        }
        _ => false,
    }
}

/// The answers an API read of what its SHAs fix ([`immutable`]), kept in
/// memory by URL and representation for as long as the API lasts: one
/// pass, or a service's requests while its configuration stays. Past
/// [`Immutable::MOST`] bytes, all kept go and keeping starts over, so an API
/// that lasts holds no more than that; a body bigger than it isn't kept.
#[derive(Default)]
pub(super) struct Immutable(Mutex<Kept>);

#[derive(Default)]
struct Kept {
    bodies: HashMap<String, Vec<u8>>,
    bytes: usize,
}

impl Immutable {
    /// The most bytes, keys and bodies, kept.
    pub(super) const MOST: usize = 16 * 1024 * 1024;

    fn kept(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.kept().bodies.get(key).cloned()
    }

    pub(super) fn keep(&self, key: String, body: Vec<u8>) {
        let size = key.len().saturating_add(body.len());
        let mut kept = self.kept();
        if size > Self::MOST || kept.bodies.contains_key(&key) {
            return;
        }
        if kept.bytes.saturating_add(size) > Self::MOST {
            *kept = Kept::default();
        }
        kept.bodies.insert(key, body);
        kept.bytes += size;
    }

    /// How many bodies, and bytes, are kept.
    #[cfg(test)]
    pub(super) fn held(&self) -> (usize, usize) {
        let kept = self.kept();
        (kept.bodies.len(), kept.bytes)
    }
}
