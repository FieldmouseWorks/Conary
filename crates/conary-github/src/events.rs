//! conaryd's events ([`conary_flow::events`], re-exported here), and
//! [`Rest`]: how its passes reach GitHub, over its REST API.

use std::sync::Arc;

pub use conary_flow::events::*;

use crate::{Api, Etags, Tokens};

/// conaryd's way to GitHub: the REST API at the runtime's `api`, asked with
/// the tokens its `token_command` prints.
pub struct Rest;

impl Connect for Rest {
    type GitHub = Api;

    fn connect(
        &self,
        runtime: &Runtime,
        etags: Option<&Etags>,
        queue: &Arc<Queue>,
    ) -> Result<Api, Box<dyn std::error::Error + Send + Sync>> {
        let tokens = Tokens::command(&runtime.token_command)?;
        Ok(passing(Api::new(&runtime.api, tokens), etags, queue))
    }
}

/// `api` as one pass asks GitHub through it: its reads on condition from
/// `etags` when there are any, the statuses it posts recorded in `queue`,
/// and stopping at the first rate limit it meets.
fn passing(api: Api, etags: Option<&Etags>, queue: &Arc<Queue>) -> Api {
    api.with_store(etags.cloned())
        .with_event_queue(Arc::clone(queue))
        .stopping_at_limits()
}

#[cfg(test)]
mod tests;
