//! `why`: the change that landed a line (burrow's `docs/CANON.md`), from
//! the ledger, or from the notes on the checkout's origin where the ledger
//! can't be reached.

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::git::{self, GitError};
use crate::id::{CommitId, ParseIdError};
use crate::ledger::Ledger;
use crate::notes::{self, Links, Note};
use crate::op::Repo;

/// What answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The signed ledger, on its box.
    Ledger,
    /// The notes ref: what the ledger said when the notes were written,
    /// signed by nothing.
    Notes,
}

/// What Conary says about one line of a checkout.
#[derive(Debug, Clone, Serialize)]
pub struct Why {
    pub repo: Repo,
    /// The commit that last changed the line.
    pub commit: CommitId,
    pub source: Source,
    /// The note of the landing that brought `commit` onto trunk, if there's
    /// one.
    pub landed: Option<Note>,
}

/// What git says about a line: its repository, the commit that last
/// changed it, and every commit from that one to the checked-out head.
#[derive(Debug, Clone)]
pub struct Blamed {
    pub repo: Repo,
    pub commit: CommitId,
    pub onto: Onto,
}

/// A blamed commit and every commit from it to the checked-out head: the
/// commits it's in. A landing brought it onto trunk when the trunk commit
/// that landing made is one of them and the one it started from isn't
/// ([`Onto::brought`]). Kept in order, so it's asked about the same way
/// every time ([`Onto::chunks`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "BTreeSet<String>")]
pub struct Onto(BTreeSet<String>);

impl Onto {
    /// Whether a landing from trunk `before` to `after` made one of these
    /// commits from one that isn't.
    pub fn brought(&self, before: &CommitId, after: &CommitId) -> bool {
        self.0.contains(after.as_str()) && !self.0.contains(before.as_str())
    }

    pub fn commits(&self) -> &BTreeSet<String> {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// These commits in order, in sets of `max` or fewer (a `max` of 0
    /// counting as 1). A landing that brought some of one set onto trunk
    /// needn't have brought these: it may have started from a commit in
    /// another set.
    pub fn chunks(&self, max: usize) -> Vec<Onto> {
        let commits: Vec<&String> = self.0.iter().collect();
        commits
            .chunks(max.max(1))
            .map(|set| set.iter().map(|&c| c.clone()).collect())
            .collect()
    }

    /// The commits as a JSON array: what an index query reads them from.
    pub(crate) fn json(&self) -> String {
        serde_json::to_string(&self.0).expect("strings serialize")
    }
}

/// Commits read from elsewhere are commit ids, in full: an abbreviated one
/// matches no landing, and would answer that nothing landed.
impl TryFrom<BTreeSet<String>> for Onto {
    type Error = ParseIdError;

    fn try_from(commits: BTreeSet<String>) -> Result<Self, Self::Error> {
        for commit in &commits {
            commit.parse::<CommitId>()?;
        }
        Ok(Self(commits))
    }
}

impl FromIterator<String> for Onto {
    fn from_iter<I: IntoIterator<Item = String>>(commits: I) -> Self {
        Self(commits.into_iter().collect())
    }
}

/// Blames `line` (from 1) of `file` in the checkout at `dir`. The checkout
/// can be trunk, a branch that merged trunk in, or any commit that holds
/// the landing. Git runs here, as whoever calls it, on that checkout's
/// config: never in conaryd for a caller.
pub fn blame(dir: &Path, file: &Path, line: u32) -> Result<Blamed, GitError> {
    let repo = git::github_repo(dir)?;
    let commit = git::blame(dir, file, line)?;
    let onto = Onto(git::descendants(dir, &commit)?);
    Ok(Blamed { repo, commit, onto })
}

impl Blamed {
    /// What `source` says about the line, given the notes of the landings
    /// it holds.
    pub fn why(self, source: Source, notes: impl IntoIterator<Item = Note>) -> Why {
        Why {
            landed: landing(&self.repo, notes, &self.onto),
            repo: self.repo,
            commit: self.commit,
            source,
        }
    }
}

/// Why `line` (from 1) of `file` in the checkout at `dir` is the way it is,
/// as the ledger says.
pub fn why(ledger: &Ledger, dir: &Path, file: &Path, line: u32) -> Result<Why, GitError> {
    let blamed = blame(dir, file, line)?;
    // The ledger is read on its own box, so nothing is left out.
    let notes: Vec<_> =
        notes::landed_onto(ledger, &blamed.repo, Some(&blamed.onto), Links::Kept).collect();
    Ok(blamed.why(Source::Ledger, notes))
}

/// Why `line` of `file` is the way it is, as the notes on the checkout's
/// origin say: fetched first, so a fresh clone can answer.
pub fn why_from_notes(dir: &Path, file: &Path, line: u32) -> Result<Why, GitError> {
    let blamed = blame(dir, file, line)?;
    let mut held = Vec::new();
    if git::fetch_notes(dir, notes::REF)? {
        for (on, text) in git::notes(dir, notes::REF, blamed.onto.commits())? {
            let note = Note::parse(&text).map_err(|error| GitError::NotANote {
                commit: on.clone(),
                error,
            })?;
            // A note sits on the trunk commit its landing made.
            if note.landing.after.as_str() != on {
                return Err(GitError::NotANote {
                    commit: on,
                    error: format!("its landing made {}", note.landing.after),
                });
            }
            held.push(note);
        }
    }
    Ok(blamed.why(Source::Notes, held))
}

/// The landing that brought a commit onto trunk, given the commits it's in:
/// the first that brought some of them ([`Onto::brought`]). A merge into a
/// branch, or a local commit, has no landing of its own and doesn't stand
/// in for one.
fn landing(repo: &Repo, notes: impl IntoIterator<Item = Note>, onto: &Onto) -> Option<Note> {
    notes
        .into_iter()
        .filter(|n| &n.repo == repo)
        .find(|n| onto.brought(&n.landing.before, &n.landing.after))
}

#[cfg(test)]
mod tests;
