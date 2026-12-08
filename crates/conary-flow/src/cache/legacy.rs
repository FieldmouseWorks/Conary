//! What came before the cache's database, in its reader's own directory:
//! the ledger writer's `etags` and the flow's `flow-etags`, a file per
//! answer, and the ledger writer's `merge-bases`, a line per merge base.
//! Nothing reads them now. The merge bases, each a call to GitHub saved,
//! move into the database, then their file goes; the answers, which hold
//! what private repositories said and would never be swept again, go.
//! It's only upkeep, so it fails nothing: what it can't do stays, for the
//! next open to try.

use std::fs;
use std::path::Path;

use conary_core::op::Repo;

use super::bases::is_commit;
use super::{Cache, SIGNATURE, TAG, now_ms};

/// The stores of a file per answer.
const STORES: [&str; 2] = [
    conary_core::layout::LEGACY_ETAGS_DIR,
    conary_core::layout::LEGACY_FLOW_ETAGS_DIR,
];

/// The merge bases' file.
const BASES: &str = conary_core::layout::LEGACY_MERGE_BASES_FILE;

/// Retires what came before the cache in `home`, moving the merge bases
/// into `cache` when there's one; with none, their file stays.
pub(super) fn retire(home: &Path, cache: Option<&Cache>) {
    for store in STORES {
        let dir = home.join(store);
        // Only a directory, not a link to one, that says it's a cache, and
        // never the cache itself, wherever it was put.
        let ours = fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
            && fs::read_to_string(dir.join(TAG)).is_ok_and(|t| t.lines().next() == Some(SIGNATURE))
            && cache.is_none_or(|c| !same(&dir, c.directory()));
        if ours {
            _ = fs::remove_dir_all(&dir);
        }
    }
    let Some(cache) = cache else {
        return;
    };
    let file = home.join(BASES);
    if !fs::symlink_metadata(&file).is_ok_and(|m| m.is_file()) {
        return;
    }
    let Ok(text) = fs::read_to_string(&file) else {
        return;
    };
    let now = now_ms();
    // A line that isn't a whole record (a torn append, say) is skipped: it
    // costs a call.
    let kept = text
        .lines()
        .filter_map(record)
        .all(|(repo, base, head, merge_base)| {
            cache.keep_merge_base(&repo, base, head, merge_base, now)
        });
    if kept {
        _ = fs::remove_file(&file);
    }
}

/// Whether `a` and `b` are one directory.
fn same(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// A line of the merge bases' file: a repository, its base and head, and
/// their merge base.
fn record(line: &str) -> Option<(Repo, &str, &str, &str)> {
    let [repo, base, head, merge_base] = line.split(' ').collect::<Vec<_>>()[..] else {
        return None;
    };
    let repo = repo.parse::<Repo>().ok()?;
    [base, head, merge_base]
        .into_iter()
        .all(is_commit)
        .then_some((repo, base, head, merge_base))
}
