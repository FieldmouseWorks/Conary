//! Whether CI's attested pass on exactly a tree covers named checks, asked
//! by a local process for itself (`cn gate-reuse covers`): a machine's own
//! deploy step, which may trust what its merge train gated on the same
//! tree rather than build those checks again (burrow's `docs/CANON.md`,
//! "Asking locally"). It is the lookup with the requester's rule taken out,
//! since nobody asks over the network, and "the same gate" put as "this
//! pass covers these checks"; every other rule is the lookup's own code.
//! It only reads, as the lookup does: nothing is recorded for the asker.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

use conary_core::CandidateLookup;
use conary_core::op::Repo;

use super::{Answer, Config, Gate, Settings, Target, Wanted, held, search};
use crate::api::ApiCause;
use crate::api::Source;
use crate::attest::{self, Gated};
use crate::train::Forge;

/// What a local caller asks: whether CI attested a pass on `tree`, which
/// `commit` of `repo` holds, that covers `checks`, each by its bare flake
/// check name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub repo: Repo,
    pub commit: String,
    pub tree: String,
    pub checks: BTreeSet<String>,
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
    let configured = settings.and_then(|s| Ok((s.config(), s.api()?)));
    match configured {
        Ok((config, api)) => covers(&api, &api, ledger, &config, asked),
        Err(e) => Answer::Unknown {
            why: format!("the gate-reuse configuration doesn't read: {e}"),
        },
    }
}

/// Whether one check run's attested pass, on a commit GitHub links to
/// `asked`'s commit or a candidate the ledger says made its tree, covers
/// every check `asked` names. It holds the pass to the lookup's rules
/// (burrow's `docs/CANON.md`, "What's a hit") but the first and the fifth:
/// GitHub says the commit holds the tree, or it's a miss; the pass's gate
/// ran on the tree alone; CI's own attestation, by the configured signer
/// and runners, says `pass` on exactly the tree; and its predicate's
/// `checks` names each check, and neither its `skipped` nor its gate's
/// `build-skip` names any. GitHub not answering, or the ledger not reading,
/// is `unknown`; so is a repository the configuration doesn't name.
pub fn covers<L: CandidateLookup + ?Sized>(
    forge: &dyn Forge,
    source: &dyn Source,
    ledger: Result<&L, String>,
    config: &Config,
    asked: &Asked,
) -> Answer {
    if asked.checks.is_empty() || asked.checks.iter().any(|c| c.trim().is_empty()) {
        return Answer::Miss {
            why: "no check is named, so nothing is covered".into(),
        };
    }
    if !attest::is_commit(&asked.commit) || !attest::is_commit(&asked.tree) {
        return Answer::Miss {
            why: "the commit or the tree isn't an object id".into(),
        };
    }
    if !config.repos.contains(&asked.repo) {
        return Answer::Unknown {
            why: format!("the gate-reuse configuration doesn't name {}", asked.repo),
        };
    }
    let repository = asked.repo.to_string();
    let target = Target {
        repo: &asked.repo,
        repository: &repository,
        commit: &asked.commit,
        tree: &asked.tree,
    };
    // GitHub's answer that the commit holds another tree, or that it has no
    // such commit, is a definite no to a caller asking about its own
    // commit; only GitHub not answering leaves it unknown.
    match held(forge, &target) {
        Ok(None) => {}
        Ok(Some(why)) => return Answer::Miss { why },
        Err(e) if matches!(e.cause(), Some(ApiCause::HttpStatus(404))) => {
            return Answer::Miss {
                why: format!("GitHub has no commit {} in {repository}", asked.commit),
            };
        }
        Err(e) => {
            return Answer::Unknown {
                why: format!("the commit's tree can't be read: {e}"),
            };
        }
    }
    search(
        forge,
        source,
        ledger,
        config,
        &target,
        &Wanted::Covers(&asked.checks),
    )
}

/// Why an attested pass, whose predicate says `gated` and whose gate is
/// `gate`, doesn't cover `named`, or `None` when it does: its predicate
/// names every one among the checks it evaluated, and none among those it
/// skipped or its gate doesn't build. A predicate that doesn't say which
/// checks it evaluated covers none: a name it never had would look like
/// one it built.
pub(super) fn uncovered(named: &BTreeSet<String>, gated: &Gated, gate: &Gate) -> Option<String> {
    let ran: BTreeSet<&str> = match &gated.checks {
        None | Some(Value::Null) => {
            return Some(
                "its predicate doesn't say which checks it ran (it has no `checks`)".into(),
            );
        }
        Some(Value::Array(names)) => match names.iter().map(Value::as_str).collect() {
            Some(names) => names,
            None => return Some("its predicate's `checks` isn't a list of names".into()),
        },
        Some(_) => return Some("its predicate's `checks` isn't a list".into()),
    };
    let not_run: Vec<&str> = named
        .iter()
        .map(String::as_str)
        .filter(|c| !ran.contains(c))
        .collect();
    let skipped: Vec<&str> = named
        .iter()
        .map(String::as_str)
        .filter(|c| gated.skipped.iter().any(|s| s == c) || gate.skips.contains(*c))
        .collect();
    let mut why = Vec::new();
    if !not_run.is_empty() {
        why.push(format!("it didn't run {not_run:?}"));
    }
    if !skipped.is_empty() {
        why.push(format!("it skipped {skipped:?}"));
    }
    (!why.is_empty()).then(|| why.join(", and "))
}
