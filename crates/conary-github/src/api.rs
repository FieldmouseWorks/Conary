//! GitHub's REST API over HTTP: [`Api`], the client that asks it, and its
//! answers to each of the traits conary-flow reaches GitHub through. REST
//! only, but for the flow's one GraphQL read: it's billed per call, not by
//! the shape of the query, and every automation on the box shares the
//! quota. The answers' shapes are conary-flow's, re-exported here.

use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use ureq::tls::{RootCerts, TlsConfig};

#[cfg(test)]
use conary_core::policy::Touched;

use crate::cache::{Cache, Etags};
use crate::tokens::Tokens;

pub use conary_flow::api::*;

#[derive(Debug, Deserialize)]
struct PullNumber {
    number: u64,
}

/// The REST API, with its tokens, and the writer's [`Etags`] if it keeps them.
pub struct Api {
    agent: ureq::Agent,
    base: String,
    tokens: Tokens,
    etags: Option<Etags>,
    /// What it read that full SHAs fix, for as long as it lasts.
    immutable: conditional::Immutable,
    /// A repository's merge methods, kept for the pass while GitHub accepts
    /// them.
    merge_methods: writes::KeptMergeMethods,
    event_queue: Option<std::sync::Arc<crate::events::Queue>>,
    /// For an API serving one pass, the first rate limit it met, which every
    /// call after it fails with unasked.
    stop: Option<Stop>,
    /// The longest one call may take, and one paged read, all its pages.
    call_for: Duration,
    read_for: Duration,
}

/// The longest one call may take, its answer read whole. GitHub answers in
/// seconds and gives up on a request itself after ten, so a call this long
/// has stalled on a connection gone quiet. Waited on, it would hold what
/// made it (a train's step, the ledger's lock) until its unit's own limit;
/// cut off, it's GitHub unavailable, and asked again later.
const CALL_FOR: Duration = Duration::from_secs(60);

impl Api {
    /// `base` is the API root, `https://api.github.com` on github.com.
    pub fn new(base: &str, tokens: Tokens) -> Self {
        Self::through(base, tokens, ureq::Proxy::try_from_env(), CALL_FOR)
    }

    /// Through `proxy`, or straight to GitHub when `None`, each call cut
    /// off at `call_for`.
    pub(crate) fn through(
        base: &str,
        tokens: Tokens,
        proxy: Option<ureq::Proxy>,
        call_for: Duration,
    ) -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(call_for))
            .proxy(proxy)
            .tls_config(
                TlsConfig::builder()
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            .user_agent("conary")
            // Every status is read here: a 304 is an answer, and which
            // errors are GitHub's limits is told from their headers.
            .http_status_as_error(false)
            .build();
        Self {
            agent: ureq::Agent::new_with_config(config),
            base: base.trim_end_matches('/').to_owned(),
            tokens,
            etags: None,
            immutable: conditional::Immutable::default(),
            merge_methods: writes::KeptMergeMethods::default(),
            event_queue: None,
            stop: None,
            call_for,
            read_for: READ_FOR,
        }
    }

    /// Record exact status response IDs so ingress can distinguish echoes
    /// from external writes, without suppressing permission revocations.
    pub fn with_event_queue(mut self, queue: std::sync::Arc<crate::events::Queue>) -> Self {
        self.event_queue = Some(queue);
        self
    }

    /// Reads ask GitHub whether what's kept in `etags` is still current, and
    /// an answer that it is costs none of the rate limit.
    pub fn with_etags(mut self, etags: Etags) -> Self {
        self.etags = Some(etags);
        self
    }

    /// [`Self::with_etags`], or every read asked in full with no store
    /// ([`crate::cache::kept`]).
    pub fn with_store(self, etags: Option<Etags>) -> Self {
        match etags {
            Some(etags) => self.with_etags(etags),
            None => self,
        }
    }

    /// The cache its answers are kept in, if any: its reader's merge bases
    /// are kept there too.
    pub fn cache(&self) -> Option<&Cache> {
        self.etags.as_ref().map(Etags::cache)
    }

    /// For an API serving one pass: once a call meets GitHub's rate limit,
    /// every call after it fails with that limit unasked, so the pass asks
    /// nothing more of a GitHub that asked to be left alone, and stops.
    pub fn stopping_at_limits(mut self) -> Self {
        self.stop = Some(Stop::default());
        self
    }

    /// The rate limit this API met, when it stops at limits and met one.
    pub fn limited(&self) -> Option<ApiError> {
        self.stop.as_ref()?.met()
    }

    /// The token for `repo`, unless this API stopped at a limit: every call
    /// with a token asks for it first.
    fn token(&self, repo: &str) -> Result<String, ApiError> {
        match self.limited() {
            Some(limit) => Err(limit),
            None => self.tokens.of(repo),
        }
    }

    /// The Authorization header for `path`: its repository's token.
    fn authorization(&self, path: &str) -> Result<String, ApiError> {
        let repo = repo_of(path)
            .ok_or_else(|| ApiError::new(format!("{}{path}: not a repository's", self.base)))?;
        Ok(format!("Bearer {}", self.token(repo)?))
    }

    /// An error status, as [`status_error`] names it, kept as the limit this
    /// API stops at when it's one.
    fn failed(&self, url: &str, response: &mut Response) -> ApiError {
        self.met(status_error(url, response))
    }

    /// `error`, kept as the limit this API stops at when it's the first.
    fn met(&self, error: ApiError) -> ApiError {
        if let Some(stop) = &self.stop {
            stop.meet(&error);
        }
        error
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        self.get_within(path, self.call_for)
    }

    /// A page of a paged read, its call cut off at what's `left` of the
    /// read.
    fn get_within<T: DeserializeOwned>(&self, path: &str, left: Duration) -> Result<T, ApiError> {
        self.get_found_within(path, left)?.ok_or_else(|| {
            ApiError::new(format!("{}{path}: not found", self.base))
                .with_cause(ApiCause::HttpStatus(404))
        })
    }

    /// `None` for a 404.
    fn get_found<T: DeserializeOwned>(&self, path: &str) -> Result<Option<T>, ApiError> {
        self.get_found_within(path, self.call_for)
    }

    /// The cut-off of a call with `left` of its read: whichever is sooner.
    fn cut(&self, left: Duration) -> Option<Duration> {
        Some(left.min(self.call_for))
    }

    /// A write: `POST`, or `PATCH` when `patch`, with a JSON body.
    fn send<T: DeserializeOwned>(
        &self,
        patch: bool,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<T, ApiError> {
        let url = format!("{}{path}", self.base);
        let request = if patch {
            self.agent.patch(&url)
        } else {
            self.agent.post(&url)
        };
        let mut response = request
            .header("Authorization", &self.authorization(path)?)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send_json(body)
            .map_err(|e| unreachable(&url, e))?;
        if !response.status().is_success() {
            return Err(self.failed(&url, &mut response));
        }
        let bytes = read(&url, &mut response)?;
        if path.split('/').nth(4) == Some("statuses")
            && let Some(queue) = &self.event_queue
        {
            let status: serde_json::Value = parse(&url, &bytes)?;
            let id = status["id"]
                .as_u64()
                .ok_or_else(|| ApiError::new("status response lacks ID"))?;
            queue
                .own_status(
                    repo_of(path).expect("authorized repository path"),
                    id,
                    crate::flow::jobs::now(),
                )
                .map_err(|_| ApiError::new("could not record owned status ID"))?;
        }
        parse(&url, &bytes)
    }

    fn pages<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<T>, ApiError> {
        let sep = if path.contains('?') { '&' } else { '?' };
        paged(path, self.read_for, |page, left| {
            let items: Vec<T> =
                self.get_within(&format!("{path}{sep}per_page=100&page={page}"), left)?;
            // A short page is the last.
            let more = items.len() == PER_PAGE;
            Ok(Page { items, more })
        })
    }
}

/// The repository (OWNER/NAME) a path is under, `/repos/OWNER/NAME/...`:
/// every path asked here is.
fn repo_of(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/repos/")?;
    let owner = rest.find('/')?;
    let end = rest[owner + 1..]
        .find(['/', '?'])
        .map_or(rest.len(), |i| owner + 1 + i);
    (owner > 0 && end > owner + 1).then(|| &rest[..end])
}

type Response = ureq::http::Response<ureq::Body>;

/// A request that got no answer. Only what asking again can fix is GitHub
/// unavailable: the network, DNS, a timeout, a connection dropped or stalled,
/// a proxy that didn't answer or is itself unavailable. A bad URL or header, a
/// proxy that refuses (its credentials, its policy), a TLS setup or an answer
/// past the size limit stays as wrong the next time. The error names the URL,
/// never the token.
pub(crate) fn unreachable(url: &str, e: ureq::Error) -> ApiError {
    let (passing, cause) = match &e {
        ureq::Error::Io(io) => (true, ApiCause::Io(io.kind())),
        ureq::Error::Timeout(_) => (true, ApiCause::Timeout),
        ureq::Error::HostNotFound => (true, ApiCause::HostNotFound),
        ureq::Error::ConnectionFailed => (true, ApiCause::ConnectionFailed),
        ureq::Error::BodyStalled => (true, ApiCause::BodyStalled),
        ureq::Error::ConnectProxyFailed(reason) => {
            let status = proxy_status(reason);
            (status.is_none_or(passing_status), ApiCause::Proxy(status))
        }
        _ => (false, ApiCause::Transport),
    };
    let what = format!("{url}: {e}");
    if passing {
        ApiError::unavailable(cause, what)
    } else {
        ApiError::new(what).with_cause(cause)
    }
}

/// The status a proxy refused a tunnel with, `None` when it gave none.
/// ureq carries it only in its reason, "proxy server responded 407/...".
fn proxy_status(reason: &str) -> Option<u16> {
    reason
        .strip_prefix("proxy server responded ")?
        .split('/')
        .next()?
        .parse()
        .ok()
}

/// Whether an error status, GitHub's or a proxy's, is a server too busy or in
/// trouble to answer just now, rather than the request refused.
pub(crate) fn passing_status(status: u16) -> bool {
    status == 429 || status >= 500
}

pub(crate) fn read(url: &str, response: &mut Response) -> Result<Vec<u8>, ApiError> {
    response
        .body_mut()
        .read_to_vec()
        .map_err(|e| unreachable(url, e))
}

fn parse<T: DeserializeOwned>(url: &str, body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|e| {
        ApiError::new(format!("{url}: {e}")).with_cause(ApiCause::InvalidJson(e.classify()))
    })
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response.headers().get(name).and_then(|v| v.to_str().ok())
}

fn etag(response: &Response) -> Option<&str> {
    header(response, "etag")
}

/// An error status, named with what GitHub said of it. GitHub's limits, a
/// 429 and its own 5xx are passing: GitHub is unavailable, not the request
/// wrong. A limit is a 403 or 429 whose headers say so (the primary one
/// spent, a secondary one's Retry-After) or whose message does: a secondary
/// limit can come with neither header, and a 403's message lost to the
/// network leaves it unknown, so unavailable too. Anything else refused, a
/// permission or validation failure, stays refused. A limit carries the wait
/// GitHub asked for, or a minute when it named none ([`holding`]).
fn status_error(url: &str, response: &mut Response) -> ApiError {
    let status = response.status().as_u16();
    let remaining_zero = header(response, "x-ratelimit-remaining") == Some("0");
    let retry_after = header(response, "retry-after").is_some();
    let wait = waited(response);
    let said = said(url, response);
    let mut what = format!("{url}: http status: {status}");
    let mut words = None;
    match &said {
        Ok(Some(s)) => {
            let errors = s
                .errors
                .as_ref()
                .map(|e| format!(" {e}"))
                .unwrap_or_default();
            let given = format!("{}{errors}", s.message);
            what = format!("{what}: {}", brief(&given));
            words = Some(given);
        }
        Ok(None) => {}
        Err(e) => what = format!("{what}, its message unread: {e}"),
    }
    // GitHub's message names which limit: "You have exceeded a secondary
    // rate limit", or "API rate limit exceeded" for the primary one.
    let message = match &said {
        Ok(Some(s)) => s.message.to_lowercase(),
        _ => String::new(),
    };
    let cause = if status == 429 {
        if remaining_zero {
            ApiCause::PrimaryRateLimit(status)
        } else {
            ApiCause::SecondaryRateLimit(status)
        }
    } else if status == 403 {
        if remaining_zero {
            ApiCause::PrimaryRateLimit(status)
        } else if retry_after || message.contains("secondary rate limit") {
            ApiCause::SecondaryRateLimit(status)
        } else if message.contains("rate limit") {
            ApiCause::PrimaryRateLimit(status)
        } else if matches!(&said, Err(e) if e.unavailable) {
            ApiCause::Http403UnreadableBody
        } else {
            ApiCause::HttpStatus(status)
        }
    } else {
        ApiCause::HttpStatus(status)
    };
    let unavailable = passing_status(status)
        || matches!(
            cause,
            ApiCause::PrimaryRateLimit(_)
                | ApiCause::SecondaryRateLimit(_)
                | ApiCause::Http403UnreadableBody
        );
    let error = if unavailable {
        ApiError::unavailable(cause, what)
    } else {
        ApiError::new(what).with_cause(cause)
    };
    let error = if error.limited() {
        holding(error, wait)
    } else {
        error
    };
    match words {
        Some(words) => error.saying(words),
        None => error,
    }
}

/// The wait a response's headers ask for, from now ([`limit::asked`]).
fn waited(response: &Response) -> Option<u64> {
    limit::asked(
        header(response, "retry-after"),
        header(response, "x-ratelimit-remaining"),
        header(response, "x-ratelimit-reset"),
        crate::flow::jobs::now(),
    )
}

/// What GitHub said of an error status: its message ("API rate limit
/// exceeded", "BadObjectState") and, for a validation failure, the errors it
/// lists. An answer that isn't such JSON isn't GitHub's and says nothing; one
/// that can't be read is an error.
#[derive(Deserialize)]
struct Said {
    message: String,
    errors: Option<serde_json::Value>,
}

fn said(url: &str, response: &mut Response) -> Result<Option<Said>, ApiError> {
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_MESSAGE)
        .read_to_vec()
        .map_err(|e| unreachable(url, e))?;
    Ok(serde_json::from_slice(&body).ok())
}

/// What GitHub said, on one line and no longer than [`MAX_SAID`] characters:
/// enough to tell its causes apart, never a page of it in each log line.
fn brief(said: &str) -> String {
    let line = said.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(MAX_SAID) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

/// The most characters of what GitHub said an error keeps.
const MAX_SAID: usize = 300;

/// The most of an error answer read for its message.
const MAX_MESSAGE: u64 = 64 * 1024;

/// RFC 3986 percent-encoding for a path segment or query value.
pub(super) fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

mod actions;
mod conditional;
mod flow;
mod flow_write;
mod history;
mod limit;
mod source;
mod writes;

#[cfg(test)]
mod tests;
