//! conaryd's passes over a GitHub that answers HTTP, through the REST
//! client: what only it meets (a call held unanswered, a rate limit named in
//! a refusal's headers, a conditional read), and the ledger and mailbox
//! around it. The rest of the runtime is conary-flow's to test, over its
//! simulator.
use super::{Connect, Queue, Runtime, passing};
use crate::{Api, Etags, Tokens, anchor};
use conary_core::log;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

mod events_concurrent;
mod events_etags;
mod events_kept;
mod events_limit;
mod events_retire;
mod github_http;

/// Each call's cut-off here: the hanging read's deadline.
const CALL_FOR: Duration = Duration::from_secs(5);

/// GitHub's REST API at `base`, through no proxy, with a token given, each
/// call cut off at [`CALL_FOR`].
fn api(base: &str) -> Api {
    Api::through(base, Tokens::given("t"), None, CALL_FOR)
}

/// conaryd's passes reaching GitHub at the runtime's `api` as [`api`] asks
/// it, and as [`super::Rest`] connects otherwise.
struct Given;

impl Connect for Given {
    type GitHub = Api;

    fn connect(
        &self,
        runtime: &Runtime,
        etags: Option<&Etags>,
        queue: &Arc<Queue>,
    ) -> Result<Api, Box<dyn std::error::Error + Send + Sync>> {
        Ok(passing(api(&runtime.api), etags, queue))
    }
}

/// A ledger at `dir`, set up with its anchor on a GitHub of its own that's
/// let go: for passes that read the ledger and anchor nothing.
fn ledger(dir: &Path) {
    let (_github, base) = github_http::GitHub::serve(|_, _| github_http::Answer::GitHub);
    anchor::init(dir, &log::key_path(dir), &api(&base), github_http::ANCHOR).unwrap();
}
