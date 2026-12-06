//! Structured API errors and their typed causes.

/// Why an [`ApiError`] happened, by kind alone: never GitHub's response body,
/// a URL, or a token, so the ledger and logs can keep it safely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiCause {
    /// An HTTP error status from GitHub (4xx or 5xx).
    HttpStatus(u16),
    /// HTTP 403 or 429 primary rate limit (`X-RateLimit-Remaining: 0`).
    PrimaryRateLimit(u16),
    /// HTTP 403 or 429 secondary rate limit (`Retry-After`, rate-limit message, or 429).
    SecondaryRateLimit(u16),
    /// HTTP 403 whose error body could not be read to tell whether it was a rate limit.
    Http403UnreadableBody,
    /// GraphQL returned a `RATE_LIMITED` error.
    GraphQlRateLimit,
    /// GraphQL returned non-rate-limit errors or no data.
    GraphQlErrors,
    /// A request hit its call timeout.
    Timeout,
    /// A paged read overran its total read deadline.
    PagedTimeout { within_secs: u32, pages: u32 },
    /// The response body stalled mid-read.
    BodyStalled,
    /// Connecting to GitHub failed.
    ConnectionFailed,
    /// DNS lookup failed.
    HostNotFound,
    /// An I/O error on the connection (dropped, reset, EOF, etc.).
    Io(std::io::ErrorKind),
    /// A proxy tunnel failed, with its HTTP status if it gave one.
    Proxy(Option<u16>),
    /// The token command exited 75 (temporarily unavailable).
    TokenUnavailable,
    /// GitHub took what the flow sent and doesn't show it yet.
    Lagging,
    /// The token command failed permanently.
    TokenFailed,
    /// GitHub's JSON response failed to parse.
    InvalidJson(serde_json::error::Category),
    /// A permanent transport error (TLS, invalid URL, oversized response, etc.).
    Transport,
}

impl std::fmt::Display for ApiCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HttpStatus(s) => write!(f, "HTTP {s}"),
            Self::PrimaryRateLimit(s) => write!(f, "HTTP {s} primary rate limit"),
            Self::SecondaryRateLimit(s) => write!(f, "HTTP {s} secondary rate limit"),
            Self::Http403UnreadableBody => f.write_str("HTTP 403 (body unreadable)"),
            Self::GraphQlRateLimit => f.write_str("GraphQL RATE_LIMITED"),
            Self::GraphQlErrors => f.write_str("GraphQL errors"),
            Self::Timeout => f.write_str("timeout"),
            Self::PagedTimeout { within_secs, pages } => {
                write!(
                    f,
                    "paged read timed out after {within_secs}s ({pages} pages)"
                )
            }
            Self::BodyStalled => f.write_str("response body stalled"),
            Self::ConnectionFailed => f.write_str("connection failed"),
            Self::HostNotFound => f.write_str("host not found"),
            Self::Io(kind) => write!(f, "I/O {kind:?}"),
            Self::Proxy(Some(s)) => write!(f, "proxy HTTP {s}"),
            Self::Proxy(None) => f.write_str("proxy failed"),
            Self::TokenUnavailable => f.write_str("token command exited 75"),
            Self::Lagging => f.write_str("not shown yet"),
            Self::TokenFailed => f.write_str("token command failed"),
            Self::InvalidJson(cat) => write!(f, "invalid JSON ({cat:?})"),
            Self::Transport => f.write_str("transport error"),
        }
    }
}

#[derive(Debug)]
pub struct ApiError {
    what: String,
    /// GitHub couldn't be asked just now: its rate limit, its own errors, or
    /// the network. Asking again later is the whole fix.
    pub unavailable: bool,
    /// What GitHub itself said of an error status, its words as it gave
    /// them: its message and any errors it listed.
    said: Option<Box<str>>,
    /// Typed cause of the failure, safe for permanent ledger records and logs.
    cause: Option<ApiCause>,
    /// For a rate limit, the seconds GitHub asked to be left alone, at most
    /// [`super::limit::MAX_WAIT`], which a `u16` holds: an error stays small
    /// enough to return by value. A wait of none is none.
    retry_after: Option<std::num::NonZeroU16>,
}

impl ApiError {
    pub fn new(what: impl Into<String>) -> Self {
        Self {
            what: what.into(),
            unavailable: false,
            said: None,
            cause: None,
            retry_after: None,
        }
    }

    /// GitHub couldn't be asked just now, for `cause`: every such error
    /// says which, so a degraded read can (Conary#678).
    pub fn unavailable(cause: ApiCause, what: impl Into<String>) -> Self {
        Self {
            what: what.into(),
            unavailable: true,
            said: None,
            cause: Some(cause),
            retry_after: None,
        }
    }

    /// The same error, with what GitHub said of it.
    pub fn saying(mut self, said: impl Into<String>) -> Self {
        self.said = Some(said.into().into_boxed_str());
        self
    }

    /// The same error, with its typed cause.
    pub fn with_cause(mut self, cause: ApiCause) -> Self {
        self.cause = Some(cause);
        self
    }

    /// What GitHub said of the error, as it gave it, when it said anything.
    pub fn said(&self) -> Option<&str> {
        self.said.as_deref()
    }

    /// The typed cause of the failure, when known.
    pub fn cause(&self) -> Option<&ApiCause> {
        self.cause.as_ref()
    }

    /// The same error, GitHub asking to be left alone `seconds`, cut to
    /// [`super::limit::MAX_WAIT`]. Asked to wait none, it waits none.
    pub(crate) fn waiting(mut self, seconds: u64) -> Self {
        let seconds =
            u16::try_from(seconds.min(super::limit::MAX_WAIT)).expect("an hour fits a u16");
        self.retry_after = std::num::NonZeroU16::new(seconds);
        self
    }

    /// For a rate limit, the seconds GitHub asked to be left alone, when it
    /// said.
    pub fn retry_after(&self) -> Option<u64> {
        self.retry_after.map(|s| u64::from(s.get()))
    }

    /// Whether this is GitHub's rate limit, primary, secondary or GraphQL's.
    pub fn limited(&self) -> bool {
        matches!(
            self.cause,
            Some(
                ApiCause::PrimaryRateLimit(_)
                    | ApiCause::SecondaryRateLimit(_)
                    | ApiCause::GraphQlRateLimit
            )
        )
    }

    /// Whether asking again later may answer: GitHub unavailable for a
    /// cause that passes. A paged read not read in full in its time may be
    /// cut short by the size of what it reads, the same each time.
    pub fn passes(&self) -> bool {
        self.unavailable && !matches!(self.cause, Some(ApiCause::PagedTimeout { .. }))
    }

    /// Whether GitHub refused a commit status write because the commit and
    /// context reached GitHub's permanent cap of 1,000 statuses (HTTP 422).
    pub fn status_cap(&self) -> bool {
        matches!(self.cause, Some(ApiCause::HttpStatus(422)))
            && self.said().is_some_and(|s| {
                s.to_ascii_lowercase()
                    .contains("maximum number of statuses")
            })
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GitHub: {}", self.what)
    }
}

impl std::error::Error for ApiError {}

/// Whether `e`, or anything it wraps, is GitHub being unavailable: asked
/// again later, it may answer.
pub fn unavailable(e: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(e), |e| e.source())
        .any(|e| e.downcast_ref::<ApiError>().is_some_and(|a| a.unavailable))
}
