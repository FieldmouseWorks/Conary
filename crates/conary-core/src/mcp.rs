//! The MCP server's side of MCP (`docs/CANON.md`): the ledger's calls
//! ([`rpc::METHODS`]) as tools, each forwarded to conaryd, which answers
//! it, and `why`, which blames the line here, in the agent's own process,
//! and asks conaryd for the landings that may have brought it onto trunk.
//! Over stdio, a line a message, as JSON-RPC 2.0 like conaryd itself.

use std::path::Path;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::notes::Note;
use crate::rpc::{self, Error, METHODS};
use crate::why::{self, Blamed, Onto, Source};

/// The MCP versions this server speaks, newest first. A client asking for
/// another gets the newest, and decides for itself. None older than
/// 2025-06-18: those take JSON-RPC batches, and a line here is one message.
pub const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18"];

const INSTRUCTIONS: &str = "Conary's ledger: every PR on this machine's repos, \
with its intent, author and session, revisions, evidence and landing. Use why \
to find the change that brought a line onto trunk, search to query past \
intents across repos, and change_get for all of a change.";

/// A call's tool name: its method's, with `_` for `.`, which tool names
/// can't hold everywhere.
pub fn tool(method: &str) -> String {
    method.replace('.', "_")
}

/// The one tool answered here, not by conaryd: git runs on the agent's
/// checkout as the agent, never as conaryd.
const WHY: &str = "why";

fn why_params() -> Value {
    json!({
        "type": "object",
        "properties": {
            "dir": {"type": "string", "description": "The checkout, as an absolute path."},
            "path": {"type": "string", "description": "The file, relative to the checkout."},
            "line": {"type": "integer", "minimum": 1},
        },
        "required": ["dir", "path", "line"],
        "additionalProperties": false,
    })
}

fn tools() -> Value {
    let describe = |name: String, description: &str, params: Value| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": params,
            "annotations": {"readOnlyHint": true, "openWorldHint": false},
        })
    };
    let mut tools: Vec<Value> = METHODS
        .iter()
        .map(|m| describe(tool(m.name), m.description, (m.params)()))
        .collect();
    tools.push(describe(
        WHY.into(),
        "Why a line is the way it is: the change whose landing brought it onto trunk, its intent, session and evidence. In a checkout on the ledger's machine.",
        why_params(),
    ));
    json!({"tools": tools})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WhyParams {
    dir: String,
    path: String,
    line: u32,
}

/// `why`: the blame here, and the landings from conaryd.
fn why(
    arguments: Map<String, Value>,
    forward: &mut impl FnMut(&str, &Value) -> Result<Value, String>,
) -> Result<Value, String> {
    let p: WhyParams =
        serde_json::from_value(Value::Object(arguments)).map_err(|e| e.to_string())?;
    let dir = Path::new(&p.dir);
    if !dir.is_absolute() {
        return Err("dir must be an absolute path".into());
    }
    let blamed = why::blame(dir, Path::new(&p.path), p.line).map_err(|e| e.to_string())?;
    let notes = landings(&blamed, forward)?;
    Ok(json!(blamed.why(Source::Ledger, notes)))
}

/// The most commits one `landings` request names: a commit is at most 67
/// bytes of its JSON (a SHA-256 id in quotes, and a comma), and the rest of
/// the request fits in the 64 KiB this leaves of a line ([`rpc::MAX_LINE`]).
const CHUNK: usize = (rpc::MAX_LINE as usize - (64 << 10)) / 67;

/// The notes of the landings that brought some of `blamed.onto` onto
/// trunk, oldest first, from conaryd: asked about [`CHUNK`] commits at a
/// time, and once more for the order when the answers hold more than one.
fn landings(
    blamed: &Blamed,
    forward: &mut impl FnMut(&str, &Value) -> Result<Value, String>,
) -> Result<Vec<Note>, String> {
    let mut ask = |onto: &Onto| -> Result<Vec<Note>, String> {
        let params = json!({"repo": blamed.repo.to_string(), "commits": onto});
        serde_json::from_value(forward("landings", &params)?)
            .map_err(|e| format!("conaryd's landings: {e}"))
    };
    let brought = |n: &Note| blamed.onto.brought(&n.landing.before, &n.landing.after);
    let parts = blamed.onto.chunks(CHUNK);
    if let [all] = parts.as_slice() {
        return ask(all);
    }
    // A part's answer holds the landings that started outside that part,
    // which may have started in another: only those that started outside
    // them all brought the line.
    let mut found = Vec::new();
    for part in &parts {
        found.extend(ask(part)?.into_iter().filter(brought));
    }
    if found.len() < 2 {
        return Ok(found);
    }
    // Each answer is in the ledger's order, but the parts aren't: asked
    // about the trunk commits those landings made, all in one part, the
    // ledger orders them.
    let made: Onto = found.iter().map(|n| n.landing.after.to_string()).collect();
    Ok(ask(&made)?.into_iter().filter(brought).collect())
}

#[derive(Deserialize)]
struct Initialize {
    #[serde(rename = "protocolVersion")]
    version: String,
}

#[derive(Deserialize)]
struct Call {
    name: String,
    #[serde(default)]
    arguments: Map<String, Value>,
}

fn params<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, Error> {
    serde_json::from_value(params.clone())
        .map_err(|e| Error::new(Error::INVALID_PARAMS, e.to_string()))
}

/// The response to one line from the client, or `None` for a
/// notification. `forward` makes a call of conaryd's: its result, or what
/// went wrong, which the agent reads as the tool's error.
pub fn answer(
    line: &str,
    mut forward: impl FnMut(&str, &Value) -> Result<Value, String>,
) -> Option<String> {
    let request = match rpc::parse(line) {
        Ok(r) => r,
        Err(refusal) => return Some(refusal),
    };
    let result = match request.method.as_str() {
        "initialize" => params::<Initialize>(&request.params).map(|p| {
            let version = VERSIONS
                .iter()
                .find(|v| **v == p.version)
                .unwrap_or(&VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "conary", "version": env!("CARGO_PKG_VERSION")},
                "instructions": INSTRUCTIONS,
            })
        }),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools()),
        "tools/call" => params::<Call>(&request.params).and_then(|p| {
            let answered = if p.name == WHY {
                why(p.arguments, &mut forward)
            } else {
                let method = METHODS
                    .iter()
                    .find(|m| tool(m.name) == p.name)
                    .ok_or_else(|| {
                        Error::new(Error::INVALID_PARAMS, format!("no tool {:?}", p.name))
                    })?;
                forward(method.name, &Value::Object(p.arguments))
            };
            let (text, failed) = match answered {
                Ok(v) => (v.to_string(), false),
                Err(e) => (e, true),
            };
            Ok(json!({"content": [{"type": "text", "text": text}], "isError": failed}))
        }),
        // Notifications (initialized, cancelled) need nothing from us.
        _ if request.id.is_none() => return None,
        other => Err(Error::new(Error::NO_METHOD, format!("no method {other:?}"))),
    };
    rpc::respond(request, result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::{ChangeId, CommitId, RevisionId};
    use crate::notes::Links;
    use crate::op::{Actor, ActorKind, Authority, Body, Repo};

    fn reply(line: &str, forward: impl FnMut(&str, &Value) -> Result<Value, String>) -> Value {
        serde_json::from_str(&answer(line, forward).unwrap()).unwrap()
    }

    fn never(method: &str, _: &Value) -> Result<Value, String> {
        panic!("forwarded {method}")
    }

    #[test]
    fn initialize_agrees_a_version() {
        let line = |v: &str| {
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
                "params": {"protocolVersion": v, "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}})
            .to_string()
        };
        let r = reply(&line("2025-06-18"), never);
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(r["result"]["serverInfo"]["name"], "conary");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        // Older versions take batches, which a line here never is.
        for older in ["2025-03-26", "2024-11-05", "1999-01-01"] {
            let r = reply(&line(older), never);
            assert_eq!(r["result"]["protocolVersion"], VERSIONS[0], "{older}");
        }
    }

    #[test]
    fn every_call_is_a_tool_with_a_name_any_client_takes() {
        let r = reply(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#, never);
        let tools = r["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), METHODS.len() + 1);
        assert_eq!(tools[METHODS.len()]["name"], WHY);
        for (t, m) in tools.iter().zip(METHODS) {
            let name = t["name"].as_str().unwrap();
            // Claude's API takes ^[a-zA-Z0-9_-]{1,64}$.
            assert!(
                name.len() <= 64
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "{name}"
            );
            assert_eq!(t["inputSchema"], (m.params)());
        }
    }

    #[test]
    fn a_tool_call_is_forwarded_as_its_method() {
        let line = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"change_get","arguments":{"repo":"o/r","pr":1}}}"#;
        let r = reply(line, |method, params| {
            assert_eq!(
                (method, params),
                ("change.get", &json!({"repo": "o/r", "pr": 1}))
            );
            Ok(json!({"pr": 1}))
        });
        assert_eq!(r["id"], 2);
        assert_eq!(r["result"]["isError"], false);
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap(),
            json!({"pr": 1})
        );
    }

    #[test]
    fn a_call_that_fails_is_the_tools_error_and_an_unknown_tool_the_protocols() {
        let line = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"change_list","arguments":{"since":"x"}}}"#;
        let r = reply(line, |_, _| Err("conaryd: invalid type".into()));
        assert_eq!(r["result"]["isError"], true);
        assert_eq!(r["result"]["content"][0]["text"], "conaryd: invalid type");
        // why's own arguments are checked here, before git or conaryd.
        for arguments in [
            json!({}),
            json!({"dir": "relative", "path": "f", "line": 1}),
            json!({"dir": "/", "path": "f", "line": 1, "repo": "o/r"}),
        ] {
            let line = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": {"name": "why", "arguments": arguments}});
            let r = reply(&line.to_string(), never);
            assert_eq!(r["result"]["isError"], true, "{arguments}");
        }
        let line =
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"change.get"}}"#;
        assert_eq!(reply(line, never)["error"]["code"], Error::INVALID_PARAMS);
    }

    #[test]
    fn notifications_get_nothing_and_unknown_methods_an_error() {
        assert!(
            answer(
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                never
            )
            .is_none()
        );
        let r = reply(
            r#"{"jsonrpc":"2.0","id":5,"method":"resources/list"}"#,
            never,
        );
        assert_eq!(r["error"]["code"], Error::NO_METHOD);
        assert_eq!(
            reply(r#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#, never)["result"],
            json!({})
        );
    }

    /// A commit id, the `n`th of the SHA-256 ones: the longest there are.
    fn commit(n: usize) -> CommitId {
        format!("{n:064x}").parse().unwrap()
    }

    #[test]
    fn a_full_part_of_a_blame_fits_in_a_request_line() {
        let longest = format!("{}/{}", "o".repeat(39), "n".repeat(100));
        let onto: Onto = (0..CHUNK).map(|n| commit(n).to_string()).collect();
        // As conaryd's client frames it, with the longest id it sends.
        let request = json!({"jsonrpc": "2.0", "id": u64::MAX, "method": "landings",
            "params": {"repo": longest, "commits": onto}});
        let line = request.to_string().len() + 1;
        assert!(line <= rpc::MAX_LINE as usize, "{line} bytes");
        // And the parts aren't needlessly small.
        assert!(line > rpc::MAX_LINE as usize * 9 / 10, "{line} bytes");
    }

    #[test]
    fn a_blame_too_big_for_one_request_is_asked_in_parts_and_answered_in_order() {
        let repo: Repo = "o/r".parse().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(
            crate::log::Lock::take(dir.path()).unwrap(),
            ed25519_dalek::SigningKey::from_bytes(&[5; 32]),
            None,
        )
        .unwrap();
        let mut land = |repo: &Repo, pr, before: CommitId, after: CommitId| {
            let change = ChangeId::new().unwrap();
            let revision = RevisionId::new(&before, &after);
            let by = Authority::Status {
                login: "steward".into(),
                id: None,
            };
            for body in [
                Body::Observe {
                    change,
                    repo: repo.clone(),
                    pr,
                    author: Actor {
                        kind: ActorKind::Person,
                        login: "p".into(),
                        id: None,
                        session: None,
                    },
                },
                Body::Revision {
                    change,
                    base: before.clone(),
                    head: after.clone(),
                },
                Body::Land {
                    change,
                    revision,
                    before,
                    after,
                    by,
                    landed_at: None,
                },
            ] {
                store.record(body).unwrap();
            }
        };
        // The blamed commit is in three parts' worth, asked in order: the
        // first part, the second, and one more commit.
        let outside = |n: usize| commit(1 << 40 | n);
        let in_second = CHUNK + 5;
        // Brought it, from the second part: the older of the two.
        land(&repo, 1, outside(1), commit(in_second));
        // Started in the second part and made a commit in the first, which
        // the first part's answer holds: it brought nothing.
        land(&repo, 2, commit(in_second), commit(7));
        // Brought it too, from the first part: the newer.
        land(&repo, 3, outside(2), commit(9));
        // Made nothing it's in, or was in another repository.
        land(&repo, 4, outside(3), outside(4));
        land(&"o/other".parse().unwrap(), 5, outside(5), commit(11));
        // Elsewhere, only a landing that started in the second part and made
        // a commit in the first: nothing brought it.
        let alone: Repo = "o/alone".parse().unwrap();
        land(&alone, 6, commit(in_second), commit(7));
        let ledger = store.ledger();

        let blamed_in = |repo: &Repo| Blamed {
            repo: repo.clone(),
            commit: commit(0),
            onto: (0..=2 * CHUNK).map(|n| commit(n).to_string()).collect(),
        };
        let blamed = blamed_in(&repo);
        let asked = std::cell::RefCell::new(Vec::new());
        let mut forward = |method: &str, params: &Value| {
            let line = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
            asked.borrow_mut().push(line.to_string().len() + 1);
            rpc::call(ledger, method, params).map_err(|e| e.message)
        };
        let notes = landings(&blamed, &mut forward).unwrap();
        let got: Vec<u64> = notes.iter().map(|n| n.pr).collect();
        assert_eq!(got, [1, 3]);
        let want: Vec<u64> =
            crate::notes::landed_onto(ledger, &repo, Some(&blamed.onto), Links::Kept)
                .map(|n| n.pr)
                .collect();
        assert_eq!(got, want);
        // Three parts, then the two landings again for their order.
        let asked = asked.take();
        assert_eq!(asked.len(), 4, "{asked:?}");
        assert!(
            asked.iter().all(|&n| n <= rpc::MAX_LINE as usize),
            "{asked:?}"
        );
        let why = blamed.why(Source::Ledger, notes);
        assert_eq!(why.landed.map(|n| n.pr), Some(1));

        let blamed = Blamed {
            repo: alone,
            ..blamed_in(&repo)
        };
        assert_eq!(landings(&blamed, &mut forward).unwrap(), []);
    }
}
