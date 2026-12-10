//! Changes read whole from `ledger-index.db`: any number of them in five
//! queries, their rows and then each child table's rows for all of them at
//! once, never a query per change.

use std::collections::HashMap;

use rusqlite::types::Value;
use rusqlite::{Connection, Row, params_from_iter};

use crate::id::ChangeId;
use crate::ledger::{Change, Classed, Degradation, Evidence, Intent, Landing, Revision};
use crate::op::{Actor, Repo};
use crate::why::Onto;

use super::IndexError;
use super::query::{decode_err, parse_enum};
use super::schema::StoredLanding;

/// Which changes a load takes. Every load gives them oldest first.
pub(crate) enum Which<'a> {
    /// One change, by its id.
    One(ChangeId),
    /// Every change, or every change in one repository.
    All(Option<&'a Repo>),
    /// Every landed change in a repository.
    Landed(&'a Repo),
    /// The landed changes in a repository whose landings brought some of
    /// `onto` onto trunk ([`Onto::brought`]).
    Onto(&'a Repo, &'a Onto),
}

impl Which<'_> {
    /// The condition on `changes` (as `c`) and its parameters.
    fn filter(&self) -> (&'static str, Vec<Value>) {
        match self {
            Self::One(id) => ("c.id = ?1", vec![id.to_string().into()]),
            Self::All(None) => ("1 = 1", Vec::new()),
            Self::All(Some(repo)) => ("c.repo = ?1 COLLATE NOCASE", vec![repo.to_string().into()]),
            Self::Landed(repo) => (
                "c.repo = ?1 COLLATE NOCASE AND c.landing_json IS NOT NULL",
                vec![repo.to_string().into()],
            ),
            // `landing_after` is set exactly when `landing_json` is, and
            // the before is read from the stored landing of those alone.
            Self::Onto(repo, onto) => (
                "c.repo = ?1 COLLATE NOCASE
                 AND c.landing_after IN (SELECT value FROM json_each(?2))
                 AND json_extract(c.landing_json, '$.before')
                     NOT IN (SELECT value FROM json_each(?2))",
                vec![repo.to_string().into(), onto.json().into()],
            ),
        }
    }
}

const CHANGE_COLUMNS: &str = "c.id, c.seq_order, c.repo, c.pr, c.author_json, c.seen, c.closed,
     c.current_rev, c.last_op_id, c.intent_summary, c.intent_body, c.intent_task,
     c.landing_json, c.undo_json, c.reverted_by, c.undone_by_json";

/// A change's own row, as read, before its children join it.
struct ChangeRow {
    id: String,
    seq_order: i64,
    repo: String,
    pr: i64,
    author_json: String,
    seen: i64,
    closed: i64,
    current_rev: Option<String>,
    last_op_id: Option<String>,
    intent: (Option<String>, Option<String>, Option<String>),
    landing_json: Option<String>,
    undo_json: Option<String>,
    reverted_by: Option<String>,
    undone_by_json: String,
}

impl ChangeRow {
    fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            seq_order: r.get(1)?,
            repo: r.get(2)?,
            pr: r.get(3)?,
            author_json: r.get(4)?,
            seen: r.get(5)?,
            closed: r.get(6)?,
            current_rev: r.get(7)?,
            last_op_id: r.get(8)?,
            intent: (r.get(9)?, r.get(10)?, r.get(11)?),
            landing_json: r.get(12)?,
            undo_json: r.get(13)?,
            reverted_by: r.get(14)?,
            undone_by_json: r.get(15)?,
        })
    }

    fn into_change(self, children: Children) -> Result<(i64, Change), IndexError> {
        let id: ChangeId = self.id.parse().map_err(|e| decode_err("change id", e))?;
        let repo: Repo = self.repo.parse().map_err(|e| decode_err("repo", e))?;
        let pr = u64::try_from(self.pr).map_err(|e| decode_err("pr", e))?;
        let author: Actor =
            serde_json::from_str(&self.author_json).map_err(|e| decode_err("author", e))?;
        let current = self
            .current_rev
            .map(|s| s.parse())
            .transpose()
            .map_err(|e| decode_err("current_rev", e))?;
        let last = self
            .last_op_id
            .map(|s| s.parse())
            .transpose()
            .map_err(|e| decode_err("last_op_id", e))?;
        let (summary, body, task) = self.intent;
        let intent = summary.map(|summary| Intent {
            summary,
            body: body.unwrap_or_default(),
            task,
        });
        let landing = self
            .landing_json
            .map(|j| serde_json::from_str::<StoredLanding>(&j).map(Landing::from))
            .transpose()
            .map_err(|e| decode_err("landing", e))?;
        let undo = self
            .undo_json
            .map(|j| serde_json::from_str(&j))
            .transpose()
            .map_err(|e| decode_err("undo", e))?;
        let reverted_by = self
            .reverted_by
            .map(|s| s.parse())
            .transpose()
            .map_err(|e| decode_err("reverted_by", e))?;
        let undone_by =
            serde_json::from_str(&self.undone_by_json).map_err(|e| decode_err("undone_by", e))?;
        Ok((
            self.seq_order,
            Change::from_index(
                id,
                repo,
                pr,
                author,
                self.seen,
                intent,
                children.revisions,
                current,
                children.evidence,
                children.classes,
                children.degradations,
                landing,
                undo,
                undone_by,
                reverted_by,
                self.closed != 0,
                last,
            ),
        ))
    }
}

/// The changes `which` takes, whole, oldest first, each with its
/// `seq_order`: five queries however many there are.
pub(crate) fn load(conn: &Connection, which: &Which<'_>) -> Result<Vec<(i64, Change)>, IndexError> {
    let (filter, values) = which.filter();
    let sql =
        format!("SELECT {CHANGE_COLUMNS} FROM changes c WHERE {filter} ORDER BY c.seq_order ASC");
    let rows: Vec<ChangeRow> = conn
        .prepare_cached(&sql)?
        .query_map(params_from_iter(&values), ChangeRow::read)?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let selected = (filter, values.as_slice());
    let mut revisions = children(
        conn,
        selected,
        "revisions",
        "x.id, x.base, x.head, x.at",
        revision,
    )?;
    let mut evidence = children(conn, selected, "evidence", EVIDENCE_COLUMNS, |r| {
        evidence(r, 1)
    })?;
    let mut classes = children(
        conn,
        selected,
        "classes",
        "x.revision, x.class, x.because, x.docs, x.policy, x.raised_json, x.at",
        classed,
    )?;
    let mut degradations = children(
        conn,
        selected,
        "degradations",
        "x.revision, x.what_json, x.why, x.at, x.restored",
        degradation,
    )?;
    rows.into_iter()
        .map(|row| {
            let children = Children {
                revisions: revisions.remove(&row.id).unwrap_or_default(),
                evidence: evidence.remove(&row.id).unwrap_or_default(),
                classes: classes.remove(&row.id).unwrap_or_default(),
                degradations: degradations.remove(&row.id).unwrap_or_default(),
            };
            row.into_change(children)
        })
        .collect()
}

/// A change's rows in the child tables, each in its own order.
struct Children {
    revisions: Vec<Revision>,
    evidence: Vec<Evidence>,
    classes: Vec<Classed>,
    degradations: Vec<Degradation>,
}

/// Every row of `table`'s (as `x`) of the changes `selected` takes, in one
/// query, by change id, each change's in their order; `read` reads a row's
/// `columns`, from the second on.
fn children<T>(
    conn: &Connection,
    (filter, values): (&str, &[Value]),
    table: &str,
    columns: &str,
    read: impl Fn(&Row<'_>) -> Result<T, IndexError>,
) -> Result<HashMap<String, Vec<T>>, IndexError> {
    let sql = format!(
        "SELECT x.change_id, {columns} FROM {table} x JOIN changes c ON c.id = x.change_id
         WHERE {filter} ORDER BY x.change_id, x.ord ASC"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut rows = stmt.query(params_from_iter(values))?;
    let mut by_change: HashMap<String, Vec<T>> = HashMap::new();
    while let Some(row) = rows.next()? {
        by_change.entry(row.get(0)?).or_default().push(read(row)?);
    }
    Ok(by_change)
}

/// One change, whole, with its `seq_order`.
pub(crate) fn load_one(
    conn: &Connection,
    id: ChangeId,
) -> Result<Option<(i64, Change)>, IndexError> {
    Ok(load(conn, &Which::One(id))?.into_iter().next())
}

fn revision(r: &Row<'_>) -> Result<Revision, IndexError> {
    let (id, base, head): (String, String, String) = (r.get(1)?, r.get(2)?, r.get(3)?);
    Ok(Revision {
        id: id.parse().map_err(|e| decode_err("revision id", e))?,
        base: base.parse().map_err(|e| decode_err("base commit", e))?,
        head: head.parse().map_err(|e| decode_err("head commit", e))?,
        at: r.get(4)?,
    })
}

/// An evidence row's columns, as [`evidence`] reads them.
pub(crate) const EVIDENCE_COLUMNS: &str =
    "x.revision, x.kind, x.check_name, x.result, x.source, x.attest_json, x.at";

/// The evidence row in `r`, its columns ([`EVIDENCE_COLUMNS`]) from `from`.
pub(crate) fn evidence(r: &Row<'_>, from: usize) -> Result<Evidence, IndexError> {
    let rev: String = r.get(from)?;
    let kind: String = r.get(from + 1)?;
    let result: String = r.get(from + 3)?;
    let attest = r
        .get::<_, Option<String>>(from + 5)?
        .map(|j| serde_json::from_str(&j))
        .transpose()
        .map_err(|e| decode_err("attest", e))?;
    Ok(Evidence {
        revision: rev.parse().map_err(|e| decode_err("evidence rev", e))?,
        kind: parse_enum(&kind, "check kind")?,
        check: r.get(from + 2)?,
        result: parse_enum(&result, "outcome")?,
        source: r.get(from + 4)?,
        attest,
        at: r.get(from + 6)?,
    })
}

fn classed(r: &Row<'_>) -> Result<Classed, IndexError> {
    let (rev, class): (String, String) = (r.get(1)?, r.get(2)?);
    let raised: String = r.get(6)?;
    Ok(Classed {
        revision: rev.parse().map_err(|e| decode_err("class rev", e))?,
        class: parse_enum(&class, "class")?,
        because: r.get(3)?,
        docs: r.get::<_, i64>(4)? != 0,
        policy: r.get(5)?,
        raised: serde_json::from_str(&raised).map_err(|e| decode_err("raised", e))?,
        at: r.get(7)?,
    })
}

fn degradation(r: &Row<'_>) -> Result<Degradation, IndexError> {
    let (rev, what): (String, String) = (r.get(1)?, r.get(2)?);
    Ok(Degradation {
        revision: rev.parse().map_err(|e| decode_err("degraded rev", e))?,
        what: serde_json::from_str(&what).map_err(|e| decode_err("degraded what", e))?,
        why: r.get(3)?,
        at: r.get(4)?,
        restored: r.get(5)?,
    })
}
