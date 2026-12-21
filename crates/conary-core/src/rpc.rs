//! The ledger's calls (`docs/CANON.md`), as conaryd serves them
//! over its socket and the MCP server offers them as tools: JSON-RPC 2.0,
//! one request per line and one response per line. Each call is in
//! [`METHODS`], with the JSON Schema of its params, so every transport
//! offers the same ones.
//!
//! Every call reads the ledger and nothing else. None runs git: a caller
//! names checkouts conaryd's user has no reason to trust, and git runs what
//! a checkout's config tells it to. `why` blames the line in the caller's
//! own process, and asks here for the `landings` that may have brought the
//! commits it's in onto trunk.

use std::ops::Deref;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::id::{ChangeId, RevisionId};
use crate::index::{SearchFilter, SearchHit};
use crate::ledger::{Change, Evidence, Ledger, Status};
use crate::notes::{self, Links, Note};
use crate::op::Repo;
use crate::why::Onto;

/// The longest request line conaryd reads. A longer one is refused, and the
/// connection closed: no call needs more, and a client with more to ask
/// asks in parts.
pub const MAX_LINE: u64 = 1 << 20;

/// A call, as `tools/list` and the docs describe it.
pub struct Method {
    pub name: &'static str,
    pub description: &'static str,
    /// The JSON Schema of its params.
    pub params: fn() -> Value,
}

pub const METHODS: &[Method] = &[
    Method {
        name: "change.get",
        description: "One change: its intent, author and session, revisions, evidence and landing. By its id, or by repo and PR.",
        params: || {
            json!({
                "type": "object",
                "properties": {
                    "change": {"type": "string", "description": "The change's id."},
                    "repo": {"type": "string", "description": "owner/name"},
                    "pr": {"type": "integer", "minimum": 1},
                },
                "additionalProperties": false,
            })
        },
    },
    Method {
        name: "change.list",
        description: "Every change the ledger holds, oldest first, each in brief; the filters narrow it.",
        params: || {
            json!({
                "type": "object",
                "properties": {
                    "repo": {"type": "string", "description": "owner/name"},
                    "session": {"type": "string", "description": "The agent session that made it."},
                    "status": {"enum": Status::ALL},
                    "since": {"type": "integer", "description": "First seen at or after this, in milliseconds since the Unix epoch."},
                },
                "additionalProperties": false,
            })
        },
    },
    Method {
        name: "evidence.query",
        description: "A change's evidence, recorded and never counted until attested: every check and review result, or one revision's.",
        params: || {
            json!({
                "type": "object",
                "properties": {
                    "change": {"type": "string", "description": "The change's id."},
                    "revision": {"type": "string", "description": "Only this revision's."},
                },
                "required": ["change"],
                "additionalProperties": false,
            })
        },
    },
    Method {
        name: "at",
        description: "Any other call, answered as the ledger stood at a time: from what its log held then.",
        params: || {
            json!({
                "type": "object",
                "properties": {
                    "time": {"type": "integer", "description": "Milliseconds since the Unix epoch."},
                    "method": {"enum": METHODS.iter().map(|m| m.name).filter(|m| *m != AT).collect::<Vec<_>>()},
                    "params": {"type": "object", "description": "That call's params."},
                },
                "required": ["time", "method"],
                "additionalProperties": false,
            })
        },
    },
    Method {
        name: "landings",
        description: "The note of every change landed in a repository, oldest first: its change, intent summary, author and session, landing and the landed revision's evidence. With commits, only those whose landing made one of them from a trunk commit that isn't. What why answers from.",
        params: || {
            json!({
                "type": "object",
                "properties": {
                    "repo": {"type": "string", "description": "owner/name"},
                    "commits": {"type": "array", "items": {"type": "string"}, "description": "Commit hashes, in full."},
                },
                "required": ["repo"],
                "additionalProperties": false,
            })
        },
    },
    Method {
        name: "search",
        description: "Full-text search over change intents (summary, body, task), ranked by relevance.",
        params: || {
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query (words, \"quoted phrases\", or term* prefixes)."},
                    "repo": {"type": "string", "description": "owner/name"},
                    "status": {"enum": Status::ALL},
                    "limit": {"type": "integer", "minimum": 1, "maximum": MAX_SEARCH_LIMIT, "description": "Maximum matches to return (default 50)."},
                },
                "required": ["query"],
                "additionalProperties": false,
            })
        },
    },
];

/// A JSON-RPC error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub code: i64,
    pub message: String,
}

impl Error {
    pub const PARSE: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const NO_METHOD: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    /// The call was well formed, and failed: the log didn't verify, say.
    pub const FAILED: i64 = -32000;

    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn params(e: impl std::fmt::Display) -> Self {
        Self::new(Self::INVALID_PARAMS, e.to_string())
    }
}

fn params<T: DeserializeOwned>(params: &Value) -> Result<T, Error> {
    // Absent params are no params.
    let params = if params.is_null() { &json!({}) } else { params };
    serde_json::from_value(params.clone()).map_err(Error::params)
}

fn repo(text: &str) -> Result<Repo, Error> {
    text.parse().map_err(Error::params)
}

fn parse_change_id(id: &str) -> Result<ChangeId, Error> {
    id.parse().map_err(Error::params)
}

/// Read-only source that answers the ledger's JSON-RPC methods: implemented by
/// both in-memory [`Ledger`] and SQLite-backed [`crate::index::LedgerIndex`].
pub trait QuerySource {
    fn get_change(&self, id: ChangeId) -> Result<Option<Change>, Error>;
    fn get_by_pr(&self, repo: &Repo, pr: u64) -> Result<Option<Change>, Error>;
    fn list_changes(
        &self,
        repo: Option<&Repo>,
        session: Option<&str>,
        status: Option<Status>,
        since: Option<i64>,
    ) -> Result<Vec<Value>, Error>;
    fn get_evidence(
        &self,
        change: ChangeId,
        revision: Option<RevisionId>,
    ) -> Result<Option<Vec<Evidence>>, Error>;
    /// The notes of the landed changes in `repo`, oldest first: with
    /// `onto`, of only those whose landings brought some of it onto trunk
    /// ([`Onto::brought`]).
    fn get_landings(&self, repo: &Repo, onto: Option<&Onto>) -> Result<Vec<Note>, Error>;
    /// Full-text search over change intents (`summary`, `body`, `task`).
    fn search_intents(&self, query: &str, filter: &SearchFilter) -> Result<Vec<SearchHit>, Error>;
}

impl QuerySource for Ledger {
    fn get_change(&self, id: ChangeId) -> Result<Option<Change>, Error> {
        Ok(self.change(id).cloned())
    }

    fn get_by_pr(&self, repo: &Repo, pr: u64) -> Result<Option<Change>, Error> {
        Ok(self.by_pr(repo, pr).cloned())
    }

    fn list_changes(
        &self,
        repo: Option<&Repo>,
        session: Option<&str>,
        status: Option<Status>,
        since: Option<i64>,
    ) -> Result<Vec<Value>, Error> {
        Ok(self
            .changes()
            .filter(|c| repo.is_none_or(|r| &c.repo == r))
            .filter(|c| session.is_none_or(|s| c.author.session.as_deref() == Some(s)))
            .filter(|c| status.is_none_or(|s| c.status() == s))
            .filter(|c| since.is_none_or(|t| c.seen >= t))
            .map(summary)
            .collect())
    }

    fn get_evidence(
        &self,
        change: ChangeId,
        revision: Option<RevisionId>,
    ) -> Result<Option<Vec<Evidence>>, Error> {
        Ok(self.change(change).map(|c| {
            c.evidence
                .iter()
                .filter(|e| revision.is_none_or(|r| e.revision == r))
                .cloned()
                .collect()
        }))
    }

    fn get_landings(&self, repo: &Repo, onto: Option<&Onto>) -> Result<Vec<Note>, Error> {
        Ok(notes::landed_onto(self, repo, onto, Links::Kept).collect())
    }

    fn search_intents(&self, query: &str, filter: &SearchFilter) -> Result<Vec<SearchHit>, Error> {
        Ok(crate::index::search_ledger(self, query, filter))
    }
}

/// A change in full, with its URL and status.
pub fn full(c: &Change) -> Value {
    let mut v = serde_json::to_value(c).expect("a change serializes");
    v["url"] = json!(c.url());
    v["status"] = json!(c.status());
    v
}

/// A change in brief, as `change.list` and `cn log` give it.
pub fn summary(c: &Change) -> Value {
    json!({
        "change": c.id.to_string(),
        "repo": c.repo.to_string(),
        "pr": c.pr,
        "url": c.url(),
        "status": c.status(),
        "author": c.author,
        "summary": c.intent.as_ref().map(|i| &i.summary),
        "task": c.intent.as_ref().and_then(|i| i.task.as_ref()),
        "landed": c.landing.as_ref().map(|l| l.after.to_string()),
        "reverts": c.undo.as_ref().map(|u| &u.reverts),
        "reverted_by": c.reverted_by,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetParams {
    change: Option<String>,
    repo: Option<String>,
    pr: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListParams {
    repo: Option<String>,
    session: Option<String>,
    status: Option<Status>,
    since: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceParams {
    change: String,
    revision: Option<RevisionId>,
}

/// The call that answers another as the ledger stood at a time, which the
/// ledger it's asked of can't: [`answer`] reads that ledger first.
const AT: &str = "at";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AtParams {
    time: i64,
    method: String,
    #[serde(default)]
    params: Value,
}

/// The call a request asks for, its params, and the time it asks the
/// ledger at: `None` for now. An `at` names one of the other calls.
fn asked(request: &Request) -> Result<(Option<i64>, String, Value), Error> {
    if request.method != AT {
        return Ok((None, request.method.clone(), request.params.clone()));
    }
    let p: AtParams = params(&request.params)?;
    if p.method == AT || !METHODS.iter().any(|m| m.name == p.method) {
        return Err(Error::params(format!(
            "at answers one of the other calls, not {:?}",
            p.method
        )));
    }
    Ok((Some(p.time), p.method, p.params))
}

const MAX_SEARCH_LIMIT: usize = 500;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LandingsParams {
    repo: String,
    #[serde(default)]
    commits: Option<Onto>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchParams {
    query: String,
    repo: Option<String>,
    status: Option<Status>,
    limit: Option<usize>,
}

/// The result of calling `method` with `params` on `ledger`. A change that
/// isn't there is `null`, not an error. An `at` is [`answer`]'s, which
/// reads the ledger it asks for first.
pub fn call(ledger: &Ledger, method: &str, raw: &Value) -> Result<Value, Error> {
    call_source(ledger, method, raw)
}

/// The result of calling `method` with `params` on any [`QuerySource`].
pub fn call_source<S: QuerySource + ?Sized>(
    source: &S,
    method: &str,
    raw: &Value,
) -> Result<Value, Error> {
    match method {
        "change.get" => {
            let p: GetParams = params(raw)?;
            let found = match (p.change, p.repo, p.pr) {
                (Some(id), None, None) => source.get_change(parse_change_id(&id)?)?,
                (None, Some(r), Some(pr)) => source.get_by_pr(&repo(&r)?, pr)?,
                _ => return Err(Error::params("give change, or repo and pr")),
            };
            Ok(found.as_ref().map_or(Value::Null, full))
        }
        "change.list" => {
            let p: ListParams = params(raw)?;
            let on = p.repo.as_deref().map(repo).transpose()?;
            let listed =
                source.list_changes(on.as_ref(), p.session.as_deref(), p.status, p.since)?;
            Ok(Value::Array(listed))
        }
        "evidence.query" => {
            let p: EvidenceParams = params(raw)?;
            let id = parse_change_id(&p.change)?;
            Ok(match source.get_evidence(id, p.revision)? {
                Some(ev) => json!(ev),
                None => Value::Null,
            })
        }
        "landings" => {
            let p: LandingsParams = params(raw)?;
            // The socket is on the ledger's own box, so nothing is left out.
            let on = repo(&p.repo)?;
            let landed = source.get_landings(&on, p.commits.as_ref())?;
            Ok(json!(landed))
        }
        "search" => {
            let p: SearchParams = params(raw)?;
            let limit = match p.limit {
                None => 50,
                Some(n @ 1..=MAX_SEARCH_LIMIT) => n,
                Some(_) => {
                    return Err(Error::params(format!(
                        "limit must be between 1 and {MAX_SEARCH_LIMIT}"
                    )));
                }
            };
            let filter = SearchFilter {
                repo: p.repo.as_deref().map(repo).transpose()?,
                status: p.status,
                limit,
            };
            let hits = source.search_intents(&p.query, &filter)?;
            Ok(json!(hits))
        }
        _ => Err(Error::new(
            Error::NO_METHOD,
            format!("no method {method:?}"),
        )),
    }
}

/// A well-formed request, as [`parse`] reads it.
#[derive(Deserialize)]
pub struct Request {
    jsonrpc: String,
    /// Absent for a notification, which gets no response. A request's is a
    /// string, a number or null.
    #[serde(skip)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

fn error(id: Value, e: &Error) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": e.code, "message": e.message}}).to_string()
}

/// The response to a line refused before it was read as a request: one
/// too long to read, say.
pub fn refused(message: &str) -> String {
    error(Value::Null, &Error::new(Error::PARSE, message))
}

/// One request line read as a request, or the response that refuses it.
pub fn parse(line: &str) -> Result<Request, String> {
    let value: Value = serde_json::from_str(line).map_err(|e| refused(&e.to_string()))?;
    let invalid =
        |id: Value, message: &str| error(id, &Error::new(Error::INVALID_REQUEST, message));
    let Value::Object(fields) = &value else {
        return Err(invalid(Value::Null, "a request is an object"));
    };
    // A null id is a request's: only an absent one makes a notification.
    let id = fields.get("id").cloned();
    if id
        .as_ref()
        .is_some_and(|i| !(i.is_null() || i.is_string() || i.is_number()))
    {
        return Err(invalid(Value::Null, "an id is a string, a number or null"));
    }
    let shown = id.clone().unwrap_or(Value::Null);
    let mut request: Request =
        serde_json::from_value(value).map_err(|e| invalid(shown.clone(), &e.to_string()))?;
    if request.jsonrpc != "2.0" {
        return Err(invalid(shown, "jsonrpc must be \"2.0\""));
    }
    request.id = id;
    Ok(request)
}

/// The response to `request` that `result` gives, or `None` for a
/// notification.
pub fn respond(request: Request, result: Result<Value, Error>) -> Option<String> {
    let id = request.id?;
    Some(match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
        Err(e) => error(id, &e),
    })
}

/// The response to one request line, or `None` for a notification.
/// `ledger` is called only once the request is well formed, so a caller
/// can refresh the ledger in it: with `None`, the ledger as it is now, and
/// with a time, as it stood then (an `at`).
pub fn answer<L: Deref<Target = Ledger>>(
    line: &str,
    ledger: impl FnOnce(Option<i64>) -> Result<L, String>,
) -> Option<String> {
    answer_with(line, |at, method, params| {
        let l = ledger(at).map_err(|e| Error::new(Error::FAILED, e))?;
        call(&l, method, params)
    })
}

/// The response to one request line, or `None` for a notification, delegating
/// execution of the parsed `(at, method, params)` to `handle` so a daemon can
/// serve live queries directly from an index while streaming historical `at`
/// queries from the op log.
pub fn answer_with(
    line: &str,
    handle: impl FnOnce(Option<i64>, &str, &Value) -> Result<Value, Error>,
) -> Option<String> {
    let request = match parse(line) {
        Ok(r) => r,
        Err(refusal) => return Some(refusal),
    };
    let result = asked(&request).and_then(|(at, method, params)| handle(at, &method, &params));
    respond(request, result)
}

#[cfg(test)]
mod tests;
