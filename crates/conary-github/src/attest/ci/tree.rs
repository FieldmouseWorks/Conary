//! Git tree path index with POSIX component-by-component symlink resolution
//! (`120000` blobs) and intermediate-directory tracking for Rust source
//! discovery, Cargo/config entry points, external module checks, and
//! negative-tree validation.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use super::{Result, git, git_bytes};

/// Indexed view of a git commit/tree separating regular files, tracked
/// symlinks (`mode 120000`), and populated directories so paths traversing
/// symlinks or `..` resolve with exact POSIX semantics.
pub(super) struct TreeIndex {
    pub(super) files: BTreeSet<String>,
    pub(super) symlinks: BTreeMap<String, String>,
    dirs: BTreeSet<String>,
}

/// Full resolution result from [`TreeIndex::resolve_with_links`].
pub(super) struct ResolvedPath {
    /// Final blob path in `TreeIndex::files`.
    pub(super) target: String,
    /// Canonical logical entry path in `files ∪ symlinks.keys()` (preserving
    /// the final file symlink path Rust opened, e.g. `src/lib.rs` for
    /// `src/lib.rs -> ../real/root.inc`, while collapsing trivial `.`/`..`
    /// segments so BFS deduplication is guaranteed to terminate).
    pub(super) logical: String,
    /// Every `(link_path, link_target)` symlink traversed during resolution.
    pub(super) links: Vec<(String, String)>,
    /// Every intermediate directory traversed via `..` (must exist on `base`
    /// for a negative tree to resolve the same path).
    pub(super) dirs: Vec<String>,
}

fn record_parent_dirs(path: &str, dirs: &mut BTreeSet<String>) {
    let mut cur = path;
    while let Some((parent, _)) = cur.rsplit_once('/') {
        if !dirs.insert(parent.to_owned()) {
            break;
        }
        cur = parent;
    }
}

impl TreeIndex {
    pub(super) fn load(repo: &Path, rev: &str) -> Result<Self> {
        let ls = git(repo, &["ls-tree", "-r", "-z", "--full-tree", rev])?;
        let mut files = BTreeSet::new();
        let mut symlinks = BTreeMap::new();
        let mut dirs = BTreeSet::new();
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
            record_parent_dirs(path, &mut dirs);
            if mode == "120000" {
                let bytes = git_bytes(repo, &["cat-file", "blob", oid])?;
                let target = std::str::from_utf8(&bytes)
                    .map_err(|e| format!("{path}: non-UTF-8 git symlink target: {e}"))?;
                symlinks.insert(path.to_owned(), target.to_owned());
            } else {
                files.insert(path.to_owned());
            }
        }
        Ok(Self {
            files,
            symlinks,
            dirs,
        })
    }

    /// Iterate over all logical entry paths in the tree (both regular files
    /// and tracked symlinks).
    pub(super) fn all_paths(&self) -> impl Iterator<Item = &String> {
        self.files.iter().chain(self.symlinks.keys())
    }

    /// Return true if `dir` is a populated directory in this git tree.
    pub(super) fn has_dir(&self, dir: &str) -> bool {
        self.dirs.contains(dir)
    }

    /// Resolve a repository-relative path component-by-component through any
    /// tracked symlinks BEFORE collapsing `..`, returning the final blob path.
    pub(super) fn resolve(&self, path: &str) -> Result<Option<String>> {
        Ok(self.resolve_with_links(path)?.map(|r| r.target))
    }

    /// Resolve a repository-relative path with exact POSIX symlink and `..`
    /// semantics, returning the resolved target path, canonical logical entry
    /// path, traversed symlinks, and traversed `..` intermediate directories.
    pub(super) fn resolve_with_links(&self, path: &str) -> Result<Option<ResolvedPath>> {
        let mut resolved: Vec<String> = Vec::new();
        let mut pending: VecDeque<String> = path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let mut used_links: Vec<(String, String)> = Vec::new();
        let mut used_dirs: Vec<String> = Vec::new();
        let mut logical: Option<String> = None;
        let mut hops = 0usize;

        while let Some(seg) = pending.pop_front() {
            match seg.as_str() {
                "" | "." => continue,
                ".." => {
                    let Some(popped) = resolved.pop() else {
                        return Err(format!("path `{path}` escapes repository root").into());
                    };
                    let mut dir_parts = resolved.clone();
                    dir_parts.push(popped);
                    used_dirs.push(dir_parts.join("/"));
                    continue;
                }
                _ => {
                    resolved.push(seg);
                    let cur = resolved.join("/");
                    if let Some(target) = self.symlinks.get(&cur) {
                        hops += 1;
                        if hops > 40 {
                            return Err(format!("git symlink loop while resolving `{path}`").into());
                        }
                        if target.starts_with('/') {
                            return Err(format!(
                                "git symlink `{cur}` points to absolute path `{target}` outside repository"
                            )
                            .into());
                        }
                        if pending.is_empty() && logical.is_none() {
                            logical = Some(cur.clone());
                        }
                        used_links.push((cur, target.clone()));
                        resolved.pop();
                        for part in target.split('/').rev() {
                            if !part.is_empty() {
                                pending.push_front(part.to_owned());
                            }
                        }
                    }
                }
            }
        }

        let final_path = resolved.join("/");
        if self.files.contains(&final_path) {
            let logical = logical.unwrap_or_else(|| final_path.clone());
            Ok(Some(ResolvedPath {
                target: final_path,
                logical,
                links: used_links,
                dirs: used_dirs,
            }))
        } else {
            Ok(None)
        }
    }
}
