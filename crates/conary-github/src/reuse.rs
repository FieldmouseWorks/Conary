//! Gate reuse ([`conary_flow::reuse`], re-exported here) under its
//! configuration file, reading GitHub through its REST client with the
//! file's tokens: as conaryd serves it ([`Lookup`]), and as a local process
//! asks it for itself ([`covers_as_configured`]).

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use conary_core::CandidateLookup;

pub use conary_flow::reuse::*;

use crate::{Api, Tokens};

/// GitHub as the lookup reads it: at `settings`' `api`, with its
/// `token_command`'s tokens, and nothing kept between runs.
fn api(settings: &Settings) -> Result<Api, String> {
    let tokens = Tokens::command(&settings.token_command).map_err(|e| e.to_string())?;
    Ok(Api::new(&settings.api, tokens))
}

/// The answer to `asked`, as [`covers`] gives it, under the gate-reuse
/// configuration at `path`, the file the lookup's service reads, so the
/// two trust the same signer and runners and read GitHub with the same
/// tokens. When the file doesn't read, nothing is trusted: `unknown`.
pub fn covers_as_configured<L: CandidateLookup + ?Sized>(
    path: &Path,
    ledger: Result<&L, String>,
    asked: &Asked,
) -> Answer {
    let settings = std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|file| {
            crate::flow::schema::load::<Settings>(&file)
                .map(|(settings, _)| settings)
                .map_err(|e| e.to_string())
        });
    let configured = settings.and_then(|s| Ok((s.config(), api(&s)?)));
    match configured {
        Ok((config, api)) => covers(&api, &api, ledger, &config, asked),
        Err(e) => Answer::Unknown {
            why: format!("the gate-reuse configuration doesn't read: {e}"),
        },
    }
}

/// The lookup as conaryd runs it: its configuration file read again at
/// each request, but for `listen`, which keeps the address it bound.
pub struct Lookup {
    settings: crate::flow::schema::Live<Settings>,
    /// The API the last request read GitHub through, kept while its root
    /// and token command stay the same, so its tokens and GitHub's keys are
    /// read once rather than at each request.
    api: Mutex<Option<(String, String, Arc<Api>)>>,
}

impl Lookup {
    /// The lookup configured by the file at `path`, read as it is now. A
    /// file that doesn't read, or whose options don't, is refused here, so a
    /// daemon never starts on one.
    pub fn open(path: &Path) -> Result<Self, String> {
        let settings =
            crate::flow::schema::Live::<Settings>::open(path).map_err(|e| e.to_string())?;
        let lookup = Self {
            settings,
            api: Mutex::default(),
        };
        lookup.configured(lookup.settings.started().clone())?;
        Ok(lookup)
    }

    /// The configuration conaryd started with: its `listen` is the one it
    /// binds.
    pub fn started(&self) -> &Settings {
        self.settings.started()
    }

    /// The answer to a request, as [`answer`] gives it, under the
    /// configuration as it reads now. When that doesn't read, nothing is
    /// trusted, so the request is refused with 503 and the gate runs; the
    /// reason goes to conaryd's log, never to the requester.
    pub fn answer<L: CandidateLookup + ?Sized>(
        &self,
        ledger: Result<&L, String>,
        now: i64,
        authorization: Option<&str>,
        body: &[u8],
    ) -> Reply {
        let read = self
            .settings
            .read()
            .map_err(|e| e.to_string())
            .and_then(|settings| self.configured(settings));
        match read {
            Ok((config, api)) => answer(&*api, &*api, ledger, &config, now, authorization, body),
            Err(e) => {
                eprintln!(
                    "conaryd: the gate-reuse configuration doesn't read, so lookups are refused: {e}"
                );
                Reply::refused(503, "the lookup's configuration doesn't read")
            }
        }
    }

    /// `settings`' configuration, and the API to read GitHub through: the
    /// last one, unless its root or token command changed.
    fn configured(&self, settings: Settings) -> Result<(Config, Arc<Api>), String> {
        let config = settings.config();
        let mut kept = self.api.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((root, command, api)) = &*kept
            && *root == settings.api
            && *command == settings.token_command
        {
            return Ok((config, Arc::clone(api)));
        }
        let api = Arc::new(api(&settings)?);
        *kept = Some((settings.api, settings.token_command, Arc::clone(&api)));
        Ok((config, api))
    }
}

#[cfg(test)]
mod tests;
