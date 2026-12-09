//! Querying `ledger-index.db`: changes, summaries, evidence, landings,
//! train candidates, and FTS5 intent search.

use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::Serialize;
use serde_json::{Value, json};

use crate::id::{CandidateId, ChangeId, CommitId, OpId, RevisionId};
use crate::ledger::{
    Candidate, Change, Classed, Degradation, Evidence, Held, Intent, Landing, Revision, Status,
    Train, Undo,
};
use crate::notes::{Links, Note};
use crate::op::{Actor, Attest, CheckKind, Degraded, Outcome, Repo};
use crate::policy::Class;

use super::IndexError;
use super::schema::StoredLanding;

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

fn decode_err(what: &str, err: impl std::fmt::Display) -> IndexError {
    IndexError::CorruptIndex(format!("invalid {what} in ledger index: {err}"))
}

/// One of the enums the index stores by name ([`crate::names`]).
fn parse_enum<T>(text: &str, what: &str) -> Result<T, IndexError>
where
    T: std::str::FromStr<Err = crate::names::UnknownName>,
{
    text.parse().map_err(|e| decode_err(what, e))
}

/// Loads one [`Change`] by id along with its revisions, evidence, classes, and
/// degradations, plus its `seq_order`.
pub(crate) fn load_change_with_order(
    conn: &Connection,
    id: ChangeId,
) -> Result<Option<(i64, Change)>, IndexError> {
    let row = conn
        .query_row(
            "SELECT seq_order, repo, pr, author_json, seen, closed, current_rev,
                    last_op_id, intent_summary, intent_body, intent_task,
                    landing_json, undo_json, reverted_by, undone_by_json
             FROM changes WHERE id = ?1",
            [id.to_string()],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                    r.get::<_, Option<String>>(13)?,
                    r.get::<_, String>(14)?,
                ))
            },
        )
        .optional()?;
    let Some((
        seq_order,
        repo_s,
        pr,
        author_json,
        seen,
        closed,
        current_rev,
        last_op_id,
        intent_summary,
        intent_body,
        intent_task,
        landing_json,
        undo_json,
        reverted_by,
        undone_by_json,
    )) = row
    else {
        return Ok(None);
    };

    let repo: Repo = repo_s.parse().map_err(|e| decode_err("repo", e))?;
    let pr = u64::try_from(pr).map_err(|e| decode_err("pr", e))?;
    let author: Actor = serde_json::from_str(&author_json).map_err(|e| decode_err("author", e))?;
    let current = current_rev
        .map(|s| s.parse::<RevisionId>())
        .transpose()
        .map_err(|e| decode_err("current_rev", e))?;
    let last = last_op_id
        .map(|s| s.parse::<OpId>())
        .transpose()
        .map_err(|e| decode_err("last_op_id", e))?;
    let intent = intent_summary.map(|summary| Intent {
        summary,
        body: intent_body.unwrap_or_default(),
        task: intent_task,
    });
    let landing: Option<Landing> = landing_json
        .map(|j| serde_json::from_str::<StoredLanding>(&j).map(Landing::from))
        .transpose()
        .map_err(|e| decode_err("landing", e))?;
    let undo: Option<Undo> = undo_json
        .map(|j| serde_json::from_str(&j))
        .transpose()
        .map_err(|e| decode_err("undo", e))?;
    let reverted_by = reverted_by
        .map(|s| s.parse::<ChangeId>())
        .transpose()
        .map_err(|e| decode_err("reverted_by", e))?;
    let undone_by: Vec<ChangeId> =
        serde_json::from_str(&undone_by_json).map_err(|e| decode_err("undone_by", e))?;

    let id_str = id.to_string();
    let revisions = load_revisions(conn, &id_str)?;
    let evidence = load_evidence_rows(conn, &id_str, None)?;
    let classes = load_classes(conn, &id_str)?;
    let degradations = load_degradations(conn, &id_str)?;

    Ok(Some((
        seq_order,
        Change::from_index(
            id,
            repo,
            pr,
            author,
            seen,
            intent,
            revisions,
            current,
            evidence,
            classes,
            degradations,
            landing,
            undo,
            undone_by,
            reverted_by,
            closed != 0,
            last,
        ),
    )))
}

pub(crate) fn load_change(conn: &Connection, id: ChangeId) -> Result<Option<Change>, IndexError> {
    Ok(load_change_with_order(conn, id)?.map(|(_, c)| c))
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

fn load_revisions(conn: &Connection, change_id: &str) -> Result<Vec<Revision>, IndexError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, base, head, at FROM revisions WHERE change_id = ?1 ORDER BY ord ASC",
    )?;
    let rows = stmt.query_map([change_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, base, head, at) = row?;
        out.push(Revision {
            id: id.parse().map_err(|e| decode_err("revision id", e))?,
            base: base.parse().map_err(|e| decode_err("base commit", e))?,
            head: head.parse().map_err(|e| decode_err("head commit", e))?,
            at,
        });
    }
    Ok(out)
}

type EvidenceRow = (String, String, String, String, String, Option<String>, i64);

fn load_evidence_rows(
    conn: &Connection,
    change_id: &str,
    revision: Option<RevisionId>,
) -> Result<Vec<Evidence>, IndexError> {
    let mut out = Vec::new();
    let collect = |row: rusqlite::Result<EvidenceRow>| -> Result<Evidence, IndexError> {
        let (rev, kind, check, result, source, attest_json, at) = row?;
        let attest: Option<Attest> = attest_json
            .map(|j| serde_json::from_str(&j))
            .transpose()
            .map_err(|e| decode_err("attest", e))?;
        Ok(Evidence {
            revision: rev.parse().map_err(|e| decode_err("evidence rev", e))?,
            kind: parse_enum::<CheckKind>(&kind, "check kind")?,
            check,
            result: parse_enum::<Outcome>(&result, "outcome")?,
            source,
            attest,
            at,
        })
    };
    if let Some(rev) = revision {
        let mut stmt = conn.prepare_cached(
            "SELECT revision, kind, check_name, result, source, attest_json, at
             FROM evidence
             WHERE change_id = ?1 AND revision = ?2
             ORDER BY ord ASC",
        )?;
        let rows = stmt.query_map(params![change_id, rev.to_string()], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?;
        for row in rows {
            out.push(collect(row)?);
        }
    } else {
        let mut stmt = conn.prepare_cached(
            "SELECT revision, kind, check_name, result, source, attest_json, at
             FROM evidence
             WHERE change_id = ?1
             ORDER BY ord ASC",
        )?;
        let rows = stmt.query_map([change_id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?;
        for row in rows {
            out.push(collect(row)?);
        }
    }
    Ok(out)
}

fn load_classes(conn: &Connection, change_id: &str) -> Result<Vec<Classed>, IndexError> {
    let mut stmt = conn.prepare_cached(
        "SELECT revision, class, because, docs, policy, raised_json, at
         FROM classes WHERE change_id = ?1 ORDER BY ord ASC",
    )?;
    let rows = stmt.query_map([change_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, i64>(6)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (rev, class, because, docs, policy, raised_json, at) = row?;
        out.push(Classed {
            revision: rev.parse().map_err(|e| decode_err("class rev", e))?,
            class: parse_enum::<Class>(&class, "class")?,
            because,
            docs: docs != 0,
            policy,
            raised: serde_json::from_str(&raised_json).map_err(|e| decode_err("raised", e))?,
            at,
        });
    }
    Ok(out)
}

fn load_degradations(conn: &Connection, change_id: &str) -> Result<Vec<Degradation>, IndexError> {
    let mut stmt = conn.prepare_cached(
        "SELECT revision, what_json, why, at, restored
         FROM degradations WHERE change_id = ?1 ORDER BY ord ASC",
    )?;
    let rows = stmt.query_map([change_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<i64>>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (rev, what_json, why, at, restored) = row?;
        let what: Degraded =
            serde_json::from_str(&what_json).map_err(|e| decode_err("degraded what", e))?;
        out.push(Degradation {
            revision: rev.parse().map_err(|e| decode_err("degraded rev", e))?,
            what,
            why,
            at,
            restored,
        });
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
/// [`crate::notes::landed`] identically.
pub(crate) fn query_landings(
    conn: &Connection,
    repo: &Repo,
    links: Links,
) -> Result<Vec<Note>, IndexError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id FROM changes
         WHERE repo = ?1 COLLATE NOCASE AND landing_json IS NOT NULL
         ORDER BY seq_order ASC",
    )?;
    let ids: Vec<String> = stmt
        .query_map([repo.to_string()], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::with_capacity(ids.len());
    for id_str in ids {
        let id: ChangeId = id_str.parse().map_err(|e| decode_err("change id", e))?;
        if let Some(c) = load_change(conn, id)?
            && let Some(landing) = &c.landing
        {
            out.push(Note::of(&c, landing, links));
        }
    }
    Ok(out)
}

/// Returns candidate commits in `repo` whose tree equals `tree`, newest first,
/// via the `(repo COLLATE NOCASE, tree, seq DESC)` covering index.
pub(crate) fn candidate_commits_for_tree(
    conn: &Connection,
    repo: &Repo,
    tree: &str,
) -> Result<Vec<String>, IndexError> {
    let mut stmt = conn.prepare_cached(
        "SELECT commit_id FROM candidates
         WHERE repo = ?1 COLLATE NOCASE AND tree = ?2
         ORDER BY seq DESC",
    )?;
    let rows = stmt
        .query_map(params![repo.to_string(), tree], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(rows)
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

/// Sanitizes an arbitrary user search string into a safe FTS5 MATCH query.
///
/// Supports quoted phrases (`"exact phrase"`) and trailing prefix wildcards
/// (`term*`), while quoting every token so punctuation (`:`, `-`, `/`, `#`,
/// `(`, `)`, `*`, `"`, SQL or FTS operators) never produces an FTS5 syntax
/// error. Returns `None` when the query contains no searchable token.
pub(crate) fn sanitize_fts_query(raw: &str) -> Option<String> {
    let mut parts = Vec::new();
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
                parts.push(format!("\"{}\"", phrase.replace('"', "\"\"")));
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
                parts.push(format!("\"{}\"*", stem.replace('"', "\"\"")));
            } else if word.chars().any(char::is_alphanumeric) {
                parts.push(format!("\"{}\"", word.replace('"', "\"\"")));
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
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
