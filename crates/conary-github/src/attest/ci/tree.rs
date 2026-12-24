//! Git tree path index with POSIX component-by-component symlink resolution
//! (`120000` blobs) for Rust source discovery, Cargo/config entry points,
//! external module checks, and negative-tree validation.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use super::{Result, git, git_bytes};

/// Indexed view of a git commit/tree separating regular files from tracked
/// symlinks (`mode 120000`) so paths traversing tracked symlinks (including
/// `current/../cases.rs` and symlinked Cargo entry points like `src/lib.rs ->
/// lib.inc`) resolve with exact POSIX symlink semantics.
pub(super) struct TreeIndex {
    pub(super) files: BTreeSet<String>,
    pub(super) symlinks: BTreeMap<String, String>,
}

pub(super) type ResolvedPath = (String, Vec<(String, String)>);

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

    /// Iterate over all logical entry paths in the tree (both regular files
    /// and tracked symlinks).
    pub(super) fn all_paths(&self) -> impl Iterator<Item = &String> {
        self.files.iter().chain(self.symlinks.keys())
    }

    /// Resolve a repository-relative path component-by-component through any
    /// tracked symlinks BEFORE collapsing `..` (matching POSIX semantics, e.g.
    /// `src/current/../cases.rs` with `src/current -> a/b` resolves to
    /// `src/a/cases.rs`). Returns `Ok(Some(resolved))` if the resolved target
    /// is a regular file in `self.files`.
    pub(super) fn resolve(&self, path: &str) -> Result<Option<String>> {
        Ok(self.resolve_with_links(path)?.map(|(p, _)| p))
    }

    /// Same as [`Self::resolve`], also returning the list of `(link_path,
    /// link_target)` symlinks traversed so negative-tree validation can verify
    /// every traversed symlink also exists on `base`.
    pub(super) fn resolve_with_links(&self, path: &str) -> Result<Option<ResolvedPath>> {
        let mut resolved: Vec<String> = Vec::new();
        let mut pending: VecDeque<String> = path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let mut used_links: Vec<(String, String)> = Vec::new();
        let mut hops = 0usize;

        while let Some(seg) = pending.pop_front() {
            match seg.as_str() {
                "" | "." => continue,
                ".." => {
                    if resolved.pop().is_none() {
                        return Err(format!("path `{path}` escapes repository root").into());
                    }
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
            Ok(Some((final_path, used_links)))
        } else {
            Ok(None)
        }
    }
}
