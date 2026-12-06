//! The PR's follow-up issue under a two-pass review ([`super::passes`]):
//! the findings the flow lists rather than fixes, filed in one issue of the
//! PR's repository that names the PR, then each answered on its thread with
//! that issue's address and resolved. No job writes any of it, and it holds
//! no label, so it starts no work of its own.
//!
//! The issue is the PR's one follow-up issue ([`Memory::followup`]), the
//! stuck role's when its job named one. The flow files it once, its body
//! naming the PR under [`MARK`], and lists each batch of findings in a
//! comment on it, whose mark names the threads it lists. Every write is
//! sent once ([`super::publish::send_once`]) and only while GitHub doesn't
//! show it: an issue the flow filed is found again by its mark among the
//! repository's newest, and a batch by its mark among the issue's comments.
use super::passes::{LISTED, Why};
use super::persist::Result;
use super::*;
use crate::api::{ApiCause, ApiError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// The mark the follow-up issue's body and each of its batches carry.
const MARK: &str = "conary-followup:v1";

/// What a mark says: the PR it's for, and the threads a batch lists.
#[derive(Serialize, Deserialize)]
struct Marked {
    pr: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    threads: Vec<String>,
}

fn mark(marked: &Marked) -> String {
    format!(
        "<!-- {MARK} {} -->",
        serde_json::to_string(marked).expect("serializable mark")
    )
}

/// The mark in `body`, if it has one that reads.
fn marked(body: &str) -> Option<Marked> {
    let prefix = format!("<!-- {MARK} ");
    let rest = &body[body.find(&prefix)? + prefix.len()..];
    serde_json::from_str(rest[..rest.find(" -->")?].trim()).ok()
}

fn lagging(what: &str) -> Box<dyn std::error::Error + Send + Sync> {
    ApiError::unavailable(ApiCause::Lagging, what).into()
}

fn listings(record: &mut Record, _: usize) -> &mut super::jobs::Sent {
    &mut record.memory.listings
}

/// The issue number an issue's address ends in.
fn number(url: &str) -> Option<u64> {
    url.rsplit_once("/issues/")?.1.parse().ok()
}

/// The reply a listed thread gets.
fn reply(url: &str, why: Why) -> String {
    let why = match why {
        Why::Below => "it's below this repository's blocking severity, so it starts no fix round",
        Why::Left => {
            "this review's two passes are done and the last fix round left it, so it goes on as a follow-up"
        }
    };
    format!("Listed in this PR's follow-up issue, {url}: {why}. {LISTED}")
}

/// File what [`super::passes::listing`] lists now: the follow-up issue,
/// found or filed; the batch, a comment on it; then each thread's answer,
/// and the thread resolved. Complete once every one of them reads back.
pub(super) fn file<G: Write>(
    github: &G,
    f: &Facts,
    record: &mut Record,
    data: &Data,
    now: u64,
) -> Result<()> {
    let planned = super::passes::listing(f, &record.memory);
    if planned.is_empty() {
        return Err("no finding to list".into());
    }
    let url = issue(github, f, record, data, now)?;
    let number = number(&url).ok_or("the follow-up issue's address names no issue")?;
    let repo = f.repo.to_string();
    let filed = || -> Result<BTreeSet<String>> {
        Ok(github
            .comments(&repo, number)?
            .into_iter()
            .filter(|c| f.settings.flow_authors.has(c.user.as_ref()))
            .filter_map(|c| marked(c.body.as_deref()?))
            .filter(|m| m.pr == f.number)
            .flat_map(|m| m.threads)
            .collect())
    };
    let shown = filed()?;
    let missing: Vec<_> = planned
        .iter()
        .filter(|(id, ..)| !shown.contains(*id))
        .collect();
    if !missing.is_empty() {
        let body = batch(f, &missing);
        let ids: Vec<_> = missing.iter().map(|(id, ..)| *id).collect();
        super::publish::send_once(
            record,
            data,
            f.number,
            (listings, 0),
            &format!("batch {} {}", f.revision.head, ids.join(",")),
            now,
            || github.comment(&repo, number, &body),
        )?;
        let shown = filed()?;
        if ids.iter().any(|id| !shown.contains(*id)) {
            return Err(lagging("the follow-up issue's list isn't on GitHub yet"));
        }
    }
    let answers: Vec<_> = planned
        .iter()
        .map(|(id, _, why)| ((*id).to_owned(), reply(&url, *why)))
        .collect();
    super::publish::answer_threads(github, f, record, data, (listings, "list"), &answers, now)
}

/// The PR's follow-up issue's address: the one it has, or the one the flow
/// filed, found by its mark, or filed now. Saved once known.
fn issue<G: Write>(
    github: &G,
    f: &Facts,
    record: &mut Record,
    data: &Data,
    now: u64,
) -> Result<String> {
    if let Some(url) = &record.memory.followup {
        return Ok(url.clone());
    }
    let repo = f.repo.to_string();
    let body = format!(
        "The follow-up issue for #{}: findings its review listed rather than fixed there, each batch a comment below.\n\n{}",
        f.number,
        mark(&Marked {
            pr: f.number,
            threads: Vec::new(),
        })
    );
    let found = github.issues(&repo)?.into_iter().find(|i| {
        f.settings.flow_authors.has(i.user.as_ref())
            && i.body
                .as_deref()
                .and_then(marked)
                .is_some_and(|m| m.pr == f.number)
    });
    let url = match found {
        Some(issue) => issue.html_url,
        None => {
            let mut opened = None;
            super::publish::send_once(
                record,
                data,
                f.number,
                (listings, 0),
                "follow-up issue",
                now,
                || {
                    opened = Some(github.open_issue(
                        &repo,
                        &format!("Follow-ups from #{}", f.number),
                        &body,
                    )?);
                    Ok(())
                },
            )?;
            opened.ok_or_else(|| lagging("the follow-up issue isn't on GitHub yet"))?
        }
    };
    record.memory.followup = Some(url.clone());
    data.save(f.number, record)?;
    Ok(url)
}

/// A batch's comment: each finding by its severity, where it is, its first
/// line and why it's listed, then the batch's mark.
fn batch(f: &Facts, listed: &[&(&str, &ReviewThread, Why)]) -> String {
    let head = &f.revision.head[..f.revision.head.len().min(10)];
    let mut body = format!("Listed from #{} at `{head}`:\n", f.number);
    for (id, t, why) in listed {
        let first = t
            .comments
            .first()
            .and_then(|c| c.body.lines().find(|l| !l.trim().is_empty()))
            .unwrap_or("(no text)");
        let first: String = first.trim().chars().take(200).collect();
        let at = t.line.map_or(String::new(), |l| format!(":{l}"));
        let why = match why {
            Why::Below => "below the blocking severity",
            Why::Left => "left after the last fix round",
        };
        body.push_str(&format!(
            "\n- {:?} `{}{at}`: {first} (review thread {id}; {why})",
            super::passes::severity(f, t),
            t.path
        ));
    }
    let threads = listed.iter().map(|(id, ..)| (*id).to_owned()).collect();
    body.push_str(&format!(
        "\n\n{}",
        mark(&Marked {
            pr: f.number,
            threads,
        })
    ));
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_reads_back_and_an_address_names_its_issue() {
        let body = format!(
            "text\n\n{}",
            mark(&Marked {
                pr: 7,
                threads: vec!["T1".into()],
            })
        );
        let m = marked(&body).unwrap();
        assert_eq!((m.pr, m.threads), (7, vec!["T1".to_owned()]));
        assert!(marked("<!-- conary-followup:v1 nope -->").is_none());
        assert_eq!(number("https://github.com/o/r/issues/12"), Some(12));
        assert_eq!(number("https://github.com/o/r/pull/12"), None);
    }
}
