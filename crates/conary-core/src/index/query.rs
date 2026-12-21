//! Querying `ledger-index.db`: changes, summaries, evidence, landings,
//! train candidates, and FTS5 intent search.

use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::Serialize;
use serde_json::{Value, json};

use crate::id::{CandidateId, ChangeId, CommitId, RevisionId};
use crate::ledger::{Candidate, Change, Evidence, Held, Ledger, Status, Train, Undo};
use crate::notes::{Links, Note};
use crate::op::{Actor, Repo};
use crate::why::Onto;

use super::IndexError;
use super::changes::{self, Which};

/// Filter parameters for [`super::LedgerIndex::search`].
#[derive(Debug, Clone, Default)]
pub struct SearchFilter {
    pub repo: Option<Repo>,
    pub status: Option<Status>,
    pub limit: usize,
}

/// One change matched by FTS5 intent search.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchHit {
    pub change: ChangeId,
    pub repo: Repo,
    pub pr: u64,
    pub url: String,
    pub status: Status,
    pub author: Actor,
    pub summary: Option<String>,
    pub task: Option<String>,
    pub landed: Option<String>,
    pub snippet: String,
    pub rank: f64,
}

pub(super) fn decode_err(what: &str, err: impl std::fmt::Display) -> IndexError {
    IndexError::CorruptIndex(format!("invalid {what} in ledger index: {err}"))
}

/// One of the enums the index stores by name ([`crate::names`]).
pub(super) fn parse_enum<T>(text: &str, what: &str) -> Result<T, IndexError>
where
    T: std::str::FromStr<Err = crate::names::UnknownName>,
{
    text.parse().map_err(|e| decode_err(what, e))
}

/// One [`Change`], whole, by id.
pub(crate) fn load_change(conn: &Connection, id: ChangeId) -> Result<Option<Change>, IndexError> {
    Ok(changes::load_one(conn, id)?.map(|(_, c)| c))
}

pub(crate) fn change_id_by_pr(
    conn: &Connection,
    repo: &Repo,
    pr: u64,
) -> Result<Option<ChangeId>, IndexError> {
    let row: Option<String> = conn
        .query_row(
            "SELECT id FROM changes WHERE repo = ?1 COLLATE NOCASE AND pr = ?2",
            params![repo.to_string(), pr as i64],
            |r| r.get(0),
        )
        .optional()?;
    row.map(|s| s.parse().map_err(|e| decode_err("change id", e)))
        .transpose()
}

pub(crate) fn load_change_by_pr(
    conn: &Connection,
    repo: &Repo,
    pr: u64,
) -> Result<Option<Change>, IndexError> {
    match change_id_by_pr(conn, repo, pr)? {
        Some(id) => load_change(conn, id),
        None => Ok(None),
    }
}

pub(crate) fn change_id_by_trunk(
    conn: &Connection,
    repo: &Repo,
    commit: &CommitId,
) -> Result<Option<ChangeId>, IndexError> {
    let row: Option<String> = conn
        .query_row(
            "SELECT id FROM changes WHERE repo = ?1 COLLATE NOCASE AND landing_after = ?2",
            params![repo.to_string(), commit.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    row.map(|s| s.parse().map_err(|e| decode_err("change id", e)))
        .transpose()
}

fn load_evidence_rows(
    conn: &Connection,
    change_id: &str,
    revision: Option<RevisionId>,
) -> Result<Vec<Evidence>, IndexError> {
    let mut out = Vec::new();
    let columns = changes::EVIDENCE_COLUMNS;
    if let Some(rev) = revision {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {columns} FROM evidence x
             WHERE x.change_id = ?1 AND x.revision = ?2 ORDER BY x.ord ASC"
        ))?;
        let mut rows = stmt.query(params![change_id, rev.to_string()])?;
        while let Some(row) = rows.next()? {
            out.push(changes::evidence(row, 0)?);
        }
    } else {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {columns} FROM evidence x WHERE x.change_id = ?1 ORDER BY x.ord ASC"
        ))?;
        let mut rows = stmt.query([change_id])?;
        while let Some(row) = rows.next()? {
            out.push(changes::evidence(row, 0)?);
        }
    }
    Ok(out)
}

/// Lists change summaries matching optional filters, oldest first, matching
/// [`crate::rpc::summary`] identically without touching child tables.
pub(crate) fn list_change_summaries(
    conn: &Connection,
    repo: Option<&Repo>,
    session: Option<&str>,
    status: Option<Status>,
    since: Option<i64>,
) -> Result<Vec<Value>, IndexError> {
    let mut sql = String::from(
        "SELECT id, repo, pr, status, author_json, intent_summary, intent_task,
                landing_after, undo_json, reverted_by
         FROM changes WHERE 1=1",
    );
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(r) = repo {
        values.push(r.to_string().into());
        sql.push_str(&format!(" AND repo = ?{} COLLATE NOCASE", values.len()));
    }
    if let Some(s) = session {
        values.push(s.to_owned().into());
        sql.push_str(&format!(" AND author_session = ?{}", values.len()));
    }
    if let Some(st) = status {
        values.push(st.as_str().to_owned().into());
        sql.push_str(&format!(" AND status = ?{}", values.len()));
    }
    if let Some(t) = since {
        values.push(t.into());
        sql.push_str(&format!(" AND seen >= ?{}", values.len()));
    }
    sql.push_str(" ORDER BY seq_order ASC");

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(values), |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, Option<String>>(7)?,
            r.get::<_, Option<String>>(8)?,
            r.get::<_, Option<String>>(9)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, repo_s, pr, status_s, author_json, summary, task, landed, undo_json, reverted_by) =
            row?;
        let pr_u64 = u64::try_from(pr).map_err(|e| decode_err("pr", e))?;
        let author: Actor =
            serde_json::from_str(&author_json).map_err(|e| decode_err("author", e))?;
        let undo: Option<Undo> = undo_json
            .map(|j| serde_json::from_str(&j))
            .transpose()
            .map_err(|e| decode_err("undo", e))?;
        let reverted_by: Option<ChangeId> = reverted_by
            .map(|s| s.parse())
            .transpose()
            .map_err(|e| decode_err("reverted_by", e))?;
        let url = format!("https://github.com/{repo_s}/pull/{pr_u64}");
        out.push(json!({
            "change": id,
            "repo": repo_s,
            "pr": pr_u64,
            "url": url,
            "status": status_s,
            "author": author,
            "summary": summary,
            "task": task,
            "landed": landed,
            "reverts": undo.as_ref().map(|u| &u.reverts),
            "reverted_by": reverted_by,
        }));
    }
    Ok(out)
}

/// Queries evidence for `change` (optionally filtered by `revision`). Returns
/// `Ok(None)` when `change` is not in the ledger.
pub(crate) fn query_evidence(
    conn: &Connection,
    change: ChangeId,
    revision: Option<RevisionId>,
) -> Result<Option<Vec<Evidence>>, IndexError> {
    let id_str = change.to_string();
    let exists: Option<i64> = conn
        .query_row("SELECT 1 FROM changes WHERE id = ?1", [&id_str], |r| {
            r.get(0)
        })
        .optional()?;
    if exists.is_none() {
        return Ok(None);
    }
    Ok(Some(load_evidence_rows(conn, &id_str, revision)?))
}

/// Returns the notes of every landed change in `repo`, oldest first, matching
/// [`crate::notes::landed`] identically, or of those whose landings brought
/// some of `onto` onto trunk: five queries however many there are.
pub(crate) fn query_landings(
    conn: &Connection,
    repo: &Repo,
    onto: Option<&Onto>,
    links: Links,
) -> Result<Vec<Note>, IndexError> {
    let which = match onto {
        Some(onto) => Which::Onto(repo, onto),
        None => Which::Landed(repo),
    };
    Ok(changes::load(conn, &which)?
        .iter()
        .filter_map(|(_, c)| Some(Note::of(c, c.landing.as_ref()?, links)))
        .collect())
}

/// Every change, or every change in `repo`, whole, oldest first: five
/// queries however many there are.
pub(crate) fn changes_in(
    conn: &Connection,
    repo: Option<&Repo>,
) -> Result<Vec<Change>, IndexError> {
    Ok(changes::load(conn, &Which::All(repo))?
        .into_iter()
        .map(|(_, c)| c)
        .collect())
}

pub(crate) fn load_train(conn: &Connection, repo: &Repo) -> Result<Option<Train>, IndexError> {
    let json: Option<String> = conn
        .query_row(
            "SELECT data_json FROM trains WHERE repo = ?1 COLLATE NOCASE",
            [repo.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    json.map(|j| serde_json::from_str(&j).map_err(|e| decode_err("train", e)))
        .transpose()
}

pub(crate) fn load_candidate(
    conn: &Connection,
    id: CandidateId,
) -> Result<Option<Candidate>, IndexError> {
    let json: Option<String> = conn
        .query_row(
            "SELECT data_json FROM candidates WHERE id = ?1",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    json.map(|j| serde_json::from_str(&j).map_err(|e| decode_err("candidate", e)))
        .transpose()
}

/// Returns the newest red-alone candidate id in `repo` for `(change, revision)`
/// directly via the partial `candidates_red_alone` index without loading or
/// deserializing candidate JSON payloads.
pub(crate) fn latest_red_alone_candidate(
    conn: &Connection,
    repo: &Repo,
    change: ChangeId,
    revision: RevisionId,
) -> Result<Option<CandidateId>, IndexError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id FROM candidates
         WHERE repo = ?1 COLLATE NOCASE
           AND sole_change_id = ?2
           AND sole_revision = ?3
           AND is_red = 1
         ORDER BY seq DESC
         LIMIT 1",
    )?;
    let row: Option<String> = stmt
        .query_row(
            params![repo.to_string(), change.to_string(), revision.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    row.map(|s| s.parse().map_err(|e| decode_err("candidate id", e)))
        .transpose()
}

/// Computes `Ledger::red_alone(repo)` directly from the index tables in
/// O(held open changes * log N) time and O(held open changes) memory, without
/// loading or deserializing candidate history.
pub(crate) fn query_red_alone(
    conn: &Connection,
    repo: &Repo,
) -> Result<Vec<CandidateId>, IndexError> {
    let Some(train) = load_train(conn, repo)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut change_stmt =
        conn.prepare_cached("SELECT status, current_rev FROM changes WHERE id = ?1")?;
    for change_id in train.held_changes() {
        let row: Option<(String, Option<String>)> = change_stmt
            .query_row([change_id.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((status_s, Some(current_s))) = row else {
            continue;
        };
        let status: Status = parse_enum(&status_s, "status")?;
        let current: RevisionId = current_s
            .parse()
            .map_err(|e| decode_err("current_rev", e))?;
        if status != Status::Open || train.held(change_id, current) != Some(Held::Red) {
            continue;
        }
        if let Some(found) = latest_red_alone_candidate(conn, repo, change_id, current)? {
            out.push(found);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QueryTerm {
    Phrase(String),
    Prefix(String),
}

fn parse_query_terms(raw: &str) -> Vec<QueryTerm> {
    let mut terms = Vec::new();
    let mut chars = raw.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == '"' {
            chars.next();
            let mut phrase = String::new();
            for c in chars.by_ref() {
                if c == '"' {
                    break;
                }
                if c != '\0' {
                    phrase.push(c);
                }
            }
            if phrase.chars().any(char::is_alphanumeric) {
                terms.push(QueryTerm::Phrase(phrase));
            }
        } else {
            let mut word = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || c == '"' {
                    break;
                }
                chars.next();
                if c != '\0' {
                    word.push(c);
                }
            }
            if let Some(stem) = word.strip_suffix('*')
                && stem.chars().any(char::is_alphanumeric)
            {
                terms.push(QueryTerm::Prefix(stem.to_owned()));
            } else if word.chars().any(char::is_alphanumeric) {
                terms.push(QueryTerm::Phrase(word));
            }
        }
    }
    terms
}

/// Sanitizes an arbitrary user search string into a safe FTS5 MATCH query.
///
/// Supports quoted phrases (`"exact phrase"`) and trailing prefix wildcards
/// (`term*`), while quoting every token so punctuation (`:`, `-`, `/`, `#`,
/// `(`, `)`, `*`, `"`, SQL or FTS operators) never produces an FTS5 syntax
/// error. Returns `None` when the query contains no searchable token.
pub(crate) fn sanitize_fts_query(raw: &str) -> Option<String> {
    let parts: Vec<String> = parse_query_terms(raw)
        .into_iter()
        .map(|term| match term {
            QueryTerm::Phrase(s) => format!("\"{}\"", s.replace('"', "\"\"")),
            QueryTerm::Prefix(s) => format!("\"{}\"*", s.replace('"', "\"\"")),
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn tokenize_lower(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn tokens_match(haystack: &[String], needle: &[String], prefix: bool) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| {
        if prefix {
            let last = needle.len() - 1;
            w[..last] == needle[..last] && w[last].starts_with(&needle[last])
        } else {
            w == needle
        }
    })
}

fn truncate_snippet(text: &str) -> String {
    const MAX_CHARS: usize = 160;
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_CHARS {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(MAX_CHARS).collect();
        out.push_str("...");
        out
    }
}

/// Searches change intents (`summary`, `body`, `task`) directly in an in-memory
/// [`Ledger`], matching the query syntax of [`search_intents`] for memory
/// fallback and `at` time-travel queries.
pub(crate) fn search_ledger(
    ledger: &Ledger,
    raw_query: &str,
    filter: &SearchFilter,
) -> Vec<SearchHit> {
    let terms: Vec<(Vec<String>, bool)> = parse_query_terms(raw_query)
        .into_iter()
        .filter_map(|t| match t {
            QueryTerm::Phrase(s) => {
                let toks = tokenize_lower(&s);
                (!toks.is_empty()).then_some((toks, false))
            }
            QueryTerm::Prefix(s) => {
                let toks = tokenize_lower(&s);
                (!toks.is_empty()).then_some((toks, true))
            }
        })
        .collect();
    if terms.is_empty() {
        return Vec::new();
    }
    let limit = if filter.limit == 0 { 50 } else { filter.limit };
    let changes: Vec<&Change> = ledger.changes().collect();
    let mut out = Vec::new();
    for c in changes.into_iter().rev() {
        if filter.repo.as_ref().is_some_and(|r| &c.repo != r) {
            continue;
        }
        let status = c.status();
        if filter.status.is_some_and(|s| status != s) {
            continue;
        }
        let Some(intent) = c.intent.as_ref() else {
            continue;
        };
        let fields: [(&str, Vec<String>); 3] = [
            (&intent.summary, tokenize_lower(&intent.summary)),
            (
                intent.task.as_deref().unwrap_or(""),
                intent
                    .task
                    .as_deref()
                    .map(tokenize_lower)
                    .unwrap_or_default(),
            ),
            (&intent.body, tokenize_lower(&intent.body)),
        ];
        if !terms.iter().all(|(needle, prefix)| {
            fields
                .iter()
                .any(|(_, hay)| tokens_match(hay, needle, *prefix))
        }) {
            continue;
        }
        let snippet = fields
            .iter()
            .find(|(_, hay)| {
                terms
                    .iter()
                    .any(|(needle, prefix)| tokens_match(hay, needle, *prefix))
            })
            .map(|(text, _)| truncate_snippet(text))
            .unwrap_or_default();
        out.push(SearchHit {
            change: c.id,
            repo: c.repo.clone(),
            pr: c.pr,
            url: c.url(),
            status,
            author: c.author.clone(),
            summary: Some(intent.summary.clone()),
            task: intent.task.clone(),
            landed: c.landing.as_ref().map(|l| l.after.to_string()),
            snippet,
            rank: 0.0,
        });
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// Searches change intents (`summary`, `body`, `task`) via FTS5.
pub(crate) fn search_intents(
    conn: &Connection,
    raw_query: &str,
    filter: &SearchFilter,
) -> Result<Vec<SearchHit>, IndexError> {
    let Some(fts_query) = sanitize_fts_query(raw_query) else {
        return Ok(Vec::new());
    };
    let limit = if filter.limit == 0 { 50 } else { filter.limit };
    let mut sql = String::from(
        "SELECT c.id, c.repo, c.pr, c.status, c.author_json,
                c.intent_summary, c.intent_task, c.landing_after,
                snippet(intent_fts, -1, '[', ']', '...', 16) AS snip,
                bm25(intent_fts) AS rank
         FROM intent_fts
         JOIN changes c ON c.seq_order = intent_fts.rowid
         WHERE intent_fts MATCH ?1",
    );
    let mut values: Vec<rusqlite::types::Value> = vec![fts_query.into()];
    if let Some(repo) = &filter.repo {
        values.push(repo.to_string().into());
        sql.push_str(&format!(" AND c.repo = ?{} COLLATE NOCASE", values.len()));
    }
    if let Some(status) = filter.status {
        values.push(status.as_str().to_owned().into());
        sql.push_str(&format!(" AND c.status = ?{}", values.len()));
    }
    values.push((limit as i64).into());
    sql.push_str(&format!(
        " ORDER BY rank ASC, c.seq_order DESC LIMIT ?{}",
        values.len()
    ));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(values), |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, Option<String>>(7)?,
            r.get::<_, String>(8)?,
            r.get::<_, f64>(9)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id_s, repo_s, pr, status_s, author_json, summary, task, landed, snippet, rank) = row?;
        let change: ChangeId = id_s.parse().map_err(|e| decode_err("change id", e))?;
        let repo: Repo = repo_s.parse().map_err(|e| decode_err("repo", e))?;
        let pr_u64 = u64::try_from(pr).map_err(|e| decode_err("pr", e))?;
        let status: Status = parse_enum(&status_s, "status")?;
        let author: Actor =
            serde_json::from_str(&author_json).map_err(|e| decode_err("author", e))?;
        let url = repo.pull_url(pr_u64);
        out.push(SearchHit {
            change,
            repo,
            pr: pr_u64,
            url,
            status,
            author,
            summary,
            task,
            landed,
            snippet,
            rank,
        });
    }
    Ok(out)
}
