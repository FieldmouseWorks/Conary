//! Git tree path index with symlink resolution (`120000` blobs) for Rust
//! source discovery, external module checks, and negative-tree validation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::{Result, git, git_bytes, inline};

/// Indexed view of a git commit/tree separating regular files from tracked
/// symlinks (`mode 120000`) so paths traversing tracked symlinks (e.g.
/// `src/current/cases.rs` where `src/current -> real`) resolve to their real
/// git object path (`src/real/cases.rs`).
pub(super) struct TreeIndex {
    pub(super) files: BTreeSet<String>,
    pub(super) symlinks: BTreeMap<String, String>,
}

impl TreeIndex {
    pub(super) fn load(repo: &Path, rev: &str) -> Result<Self> {
        let ls = git(repo, &["ls-tree", "-r", "-z", rev])?;
        let mut files = BTreeSet::new();
        let mut symlinks = BTreeMap::new();
        for entry in ls.split('\0') {
            if entry.is_empty() {
                continue;
            }
            let Some((meta, path)) = entry.split_once('\t') else {
                continue;
            };
            let mut parts = meta.split_whitespace();
            let mode = parts.next().unwrap_or("");
            let _kind = parts.next();
            let oid = parts.next().unwrap_or("");
            if mode == "120000" {
                let bytes = git_bytes(repo, &["cat-file", "blob", oid])?;
                let target = std::str::from_utf8(&bytes)
                    .map_err(|e| format!("{path}: non-UTF-8 git symlink target: {e}"))?;
                symlinks.insert(path.to_owned(), target.to_owned());
            } else {
                files.insert(path.to_owned());
            }
        }
        Ok(Self { files, symlinks })
    }

    /// Resolve a repository-relative path through any tracked symlinks (up to
    /// 40 hops). Returns:
    /// - `Ok(Some(resolved))` when `resolved` is a regular file in `self.files`
    /// - `Ok(None)` when the path does not exist in the tree
    /// - `Err(_)` if a symlink loops, is absolute, or escapes the repo root
    pub(super) fn resolve(&self, path: &str) -> Result<Option<String>> {
        if self.symlinks.is_empty() {
            return Ok(self.files.contains(path).then(|| path.to_owned()));
        }
        let mut cur = match inline::normalize_rel_path(path) {
            Some(p) => p,
            None => return Ok(None),
        };
        for _ in 0..40 {
            if self.files.contains(&cur) {
                return Ok(Some(cur));
            }
            // Check every prefix component from shortest to longest for a symlink.
            let segments: Vec<&str> = cur.split('/').collect();
            let mut expanded = None;
            for i in 1..=segments.len() {
                let prefix = segments[..i].join("/");
                if let Some(target) = self.symlinks.get(&prefix) {
                    if target.starts_with('/') {
                        return Err(format!(
                            "git symlink `{prefix}` points to absolute path `{target}` outside repository"
                        )
                        .into());
                    }
                    let parent = if i > 1 {
                        segments[..i - 1].join("/")
                    } else {
                        String::new()
                    };
                    let mut combined = if parent.is_empty() {
                        target.clone()
                    } else {
                        format!("{parent}/{target}")
                    };
                    if i < segments.len() {
                        combined.push('/');
                        combined.push_str(&segments[i..].join("/"));
                    }
                    let Some(norm) = inline::normalize_rel_path(&combined) else {
                        return Err(format!(
                            "git symlink `{prefix}` -> `{target}` escapes repository root"
                        )
                        .into());
                    };
                    expanded = Some(norm);
                    break;
                }
            }
            match expanded {
                Some(next) => cur = next,
                None => return Ok(None),
            }
        }
        Err(format!("git symlink loop while resolving `{path}`").into())
    }
}
