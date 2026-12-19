//! Merge bases GitHub worked out. The merge base of two commits never
//! changes, so each pair is asked about once: that's what lets sync check
//! every recently closed PR's whole revision on every run without asking
//! GitHub again. A merge base names a revision the ledger records, so only
//! whole commit ids go in or come out: a row that isn't one is a miss.

use std::collections::HashMap;

use conary_core::op::Repo;
use rusqlite::OptionalExtension;

use super::{Cache, now_ms};
use crate::api::{ApiError, Source};

/// A run's merge bases: those it asked, and the cache's, when there is one.
pub struct MergeBases {
    cache: Option<Cache>,
    known: HashMap<Key, String>,
}

/// A repo, in its one spelling ([`Repo::canonical`]), and two commits in
/// it. GitHub ignores case in a repository's name, so two spellings of one
/// are one key.
type Key = (String, String, String);

/// Whether `s` is a whole commit id, as GitHub gives them.
pub(crate) fn is_commit(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl MergeBases {
    /// Merge bases kept in `cache`, or, with none, only for this run.
    pub fn new(cache: Option<&Cache>) -> Self {
        Self {
            cache: cache.cloned(),
            known: HashMap::new(),
        }
    }

    /// The underlying cache, if any.
    pub(crate) fn cache(&self) -> Option<&Cache> {
        self.cache.as_ref()
    }

    /// The merge base of `base` and `head` in `repo`, from GitHub the first
    /// time. A cache that fails is only a miss.
    pub fn get(
        &mut self,
        source: &dyn Source,
        repo: &Repo,
        base: &str,
        head: &str,
    ) -> Result<String, ApiError> {
        let key = (repo.canonical(), base.to_owned(), head.to_owned());
        if let Some(known) = self.known.get(&key) {
            return Ok(known.clone());
        }
        if let Some(kept) = self
            .cache
            .as_ref()
            .and_then(|c| c.merge_base(repo, base, head))
        {
            self.known.insert(key, kept.clone());
            return Ok(kept);
        }
        let asked = source.merge_base(&repo.to_string(), base, head)?;
        if let Some(cache) = &self.cache {
            cache.keep_merge_base(repo, base, head, &asked, now_ms());
        }
        self.known.insert(key, asked.clone());
        Ok(asked)
    }
}

impl Cache {
    /// The merge base kept for `base` and `head` in `repo`, in any spelling
    /// of it.
    pub fn merge_base(&self, repo: &Repo, base: &str, head: &str) -> Option<String> {
        if !(is_commit(base) && is_commit(head)) {
            return None;
        }
        let repo = repo.canonical();
        self.run(|conn| {
            conn.prepare_cached(
                "SELECT merge_base FROM merge_bases WHERE repo = ?1 AND base = ?2 AND head = ?3",
            )?
            .query_row([&repo, base, head], |r| r.get::<_, String>(0))
            .optional()
        })
        .ok()
        .flatten()
        .filter(|m| is_commit(m))
    }

    /// Keeps `merge_base` as that of `base` and `head` in `repo`. Only whole
    /// commit ids are kept; failing to keep one is only a miss next time.
    pub fn keep_merge_base(
        &self,
        repo: &Repo,
        base: &str,
        head: &str,
        merge_base: &str,
        now: i64,
    ) -> bool {
        if ![base, head, merge_base].into_iter().all(is_commit) {
            return false;
        }
        let repo = repo.canonical();
        self.run(|conn| {
            conn.prepare_cached(
                "INSERT INTO merge_bases (repo, base, head, merge_base, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (repo, head, base) DO UPDATE SET
                    merge_base = excluded.merge_base, updated_at = excluded.updated_at",
            )?
            .execute(rusqlite::params![repo, base, head, merge_base, now])
        })
        .is_ok()
    }
}
