//! Reads asked on condition: GitHub's answer kept with its ETag (the
//! [`crate::Etags`] an API is given), sent back as `If-None-Match`, and the kept
//! body used only when GitHub answers 304 that it's current.

use std::time::Duration;

use serde::de::DeserializeOwned;

use super::{Api, ApiError, failed, parse, read, unreachable};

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
        let start = std::time::Instant::now();
        if let Some((etag, kept)) = self.etags.as_ref().and_then(|e| e.get(&url)) {
            match self.ask(path, &url, left, Some(&etag))? {
                Answer::Current => {
                    if let Ok(value) = parse(&url, &kept) {
                        return Ok(Some(value));
                    }
                }
                Answer::New(body) => return parse(&url, &body).map(Some),
                Answer::NotFound => return Ok(None),
            }
        }
        match self.ask(path, &url, left.saturating_sub(start.elapsed()), None)? {
            Answer::New(body) => parse(&url, &body).map(Some),
            Answer::NotFound => Ok(None),
            Answer::Current => Err(unasked(&url)),
        }
    }

    /// One GET of `url`, sending `etag` back as `If-None-Match` when given.
    fn ask(
        &self,
        path: &str,
        url: &str,
        left: Duration,
        etag: Option<&str>,
    ) -> Result<Answer, ApiError> {
        let mut request = self
            .agent
            .get(url)
            .header("Authorization", &self.authorization(path)?)
            .header("Accept", "application/vnd.github+json")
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
                    _ = etags.put(url, etag, &body);
                }
                Ok(Answer::New(body))
            }
            _ => Err(failed(url, &mut response)),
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
