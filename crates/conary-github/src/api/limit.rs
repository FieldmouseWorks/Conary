//! GitHub's rate limits as its answers name them: the wait a refusal's
//! headers ask for, and GraphQL's limit among its errors. What a limit holds
//! and the stop it makes are conary-flow's ([`conary_flow::api::Stop`]).

use super::{ApiCause, ApiError, holding};

/// GraphQL's limit, when its errors name it (`RATE_LIMITED`), holding for
/// the wait `asked` for.
pub(super) fn graphql(errors: &[serde_json::Value], asked: Option<u64>) -> Option<ApiError> {
    errors.iter().any(|e| e["type"] == "RATE_LIMITED").then(|| {
        holding(
            ApiError::unavailable(ApiCause::GraphQlRateLimit, "GitHub GraphQL rate limit"),
            asked,
        )
    })
}

/// The seconds GitHub asked to be left alone, from a refusal's headers, as
/// its rate-limit guidance has it: `Retry-After` when given, or, the primary
/// limit spent (`X-RateLimit-Remaining: 0`), until `X-RateLimit-Reset`, an
/// epoch second, from `now`. `None` when it gave neither, or neither reads
/// as a whole number of seconds (an HTTP date isn't one): no wait named,
/// which [`holding`] makes [`super::UNSAID_WAIT`].
pub(super) fn asked(
    retry_after: Option<&str>,
    remaining: Option<&str>,
    reset: Option<&str>,
    now: u64,
) -> Option<u64> {
    if let Some(seconds) = retry_after.and_then(|s| s.trim().parse().ok()) {
        return Some(seconds);
    }
    if remaining.map(str::trim) == Some("0") {
        let reset: u64 = reset?.trim().parse().ok()?;
        return Some(reset.saturating_sub(now));
    }
    None
}
