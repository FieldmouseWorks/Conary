//! Git-only planning for the reusable attestation workflow. No candidate
//! hooks, filters or programs run while deriving the attested identities.
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

pub mod cargo_inspect;
pub mod removal;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(crate) fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// Resolve `repo` to the git repository root (for non-bare repositories) so
/// passing a subdirectory (e.g. `repo/src`) never narrows `diff-tree` or
/// `ls-tree` pathspecs.
pub(crate) fn repo_root(repo: &Path) -> Result<PathBuf> {
    let bare = git(repo, &["rev-parse", "--is-bare-repository"])?;
    if bare.trim() == "true" {
        return Ok(repo.to_path_buf());
    }
    let top = git(repo, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(top.trim()))
}

/// Validate a full lowercase hex git object ID (SHA-1 or SHA-256).
pub fn oid(id: &str) -> Result<()> {
    if !matches!(id.len(), 40 | 64)
        || !id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err("CI requires full lowercase git object IDs".into());
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct Plan {
    /// Merge-base commit OID.
    pub base: String,
    /// Merge-base git tree OID (`base^{tree}`), used as the mandatory old-code control.
    pub base_tree: String,
    /// Candidate head git tree OID (`head^{tree}`), used as the mandatory positive control.
    pub head_tree: String,
    /// Negative tree OID when dedicated test files were added or modified
    /// alongside non-test changes; `None` otherwise.
    pub tree: Option<String>,
    /// Dedicated test files added or modified in this revision (when `tree` is `Some`).
    pub tests: Vec<String>,
    /// All dedicated test paths changed (added, modified, or deleted) between
    /// `base` and `head`.
    pub test_paths: Vec<String>,
    /// All non-test paths changed (added, modified, or deleted) between `base`
    /// and `head`.
    pub non_test_paths: Vec<String>,
    /// Byte-identical `(old_path, new_path)` dedicated test-file moves
    /// (identical git mode and blob OID, 1-to-1 matched).
    #[serde(default)]
    pub moved_test_paths: Vec<(String, String)>,
    /// Where the PR deletes a test file, the trees a failure on `tree` is
    /// judged by. Never signed.
    pub judging: Option<removal::Judging>,
}

// Dedicated test-file path rules documented in docs/ci-attestation.md. Git's
// glob pathspec implements them, including **, without a second glob engine.
const TESTS: &[&str] = &[
    ":(glob)tests/**",
    ":(glob)**/tests.rs",
    ":(glob)**/tests/**",
    ":(glob)**/test_*.py",
    ":(glob)**/*_test.*",
    ":(glob)**/*.test.ts",
    ":(glob)**/*.test.tsx",
    ":(glob)**/*.test.js",
    ":(glob)**/*.test.jsx",
    ":(glob)**/*.test.mjs",
    ":(glob)**/*.test.cjs",
    ":(glob)**/*.spec.ts",
    ":(glob)**/*.spec.tsx",
    ":(glob)**/*.spec.js",
    ":(glob)**/*.spec.jsx",
    ":(glob)**/*.spec.mjs",
    ":(glob)**/*.spec.cjs",
    ":(glob)**/*_spec.rb",
    ":(glob)src/test/**",
];

/// Match pure byte-identical test-file moves (identical mode and blob ID,
/// 1-to-1) and report whether any dedicated test file was added or modified
/// beyond those pure moves.
fn match_test_moves(tests: &[removal::Change]) -> (bool, Vec<(String, String)>) {
    let mut deleted = HashMap::<(&str, &str), Vec<&str>>::new();
    for change in tests.iter().filter(|c| c.deletes) {
        deleted
            .entry((&change.was_mode, &change.was_id))
            .or_default()
            .push(&change.path);
    }
    let mut moved = Vec::new();
    let mut adds = false;
    for change in tests {
        if change.deletes {
            continue;
        }
        if !change.added {
            adds = true;
            continue;
        }
        match deleted.get_mut(&(change.mode.as_str(), change.id.as_str())) {
            Some(paths) if !paths.is_empty() => {
                let old_path = paths.remove(0);
                moved.push((old_path.to_owned(), change.path.clone()));
            }
            _ => {
                adds = true;
            }
        }
    }
    (adds, moved)
}

pub fn plan(repo: &Path, base: &str, head: &str) -> Result<Plan> {
    let root = repo_root(repo)?;
    let repo = root.as_path();
    oid(base)?;
    oid(head)?;
    let base = git(repo, &["merge-base", base, head])?.trim().to_owned();
    let base_tree = git(repo, &["rev-parse", &format!("{base}^{{tree}}")])?
        .trim()
        .to_owned();
    let head_tree = git(repo, &["rev-parse", &format!("{head}^{{tree}}")])?
        .trim()
        .to_owned();
    oid(&base_tree)?;
    oid(&head_tree)?;

    let changes = removal::changes(repo, &base, head, true)?;
    let all = removal::changes(repo, &base, head, false)?;

    let test_path_set: BTreeSet<String> = changes.iter().map(|c| c.path.clone()).collect();
    let test_paths: Vec<String> = test_path_set.iter().cloned().collect();
    let non_test_paths: Vec<String> = all
        .iter()
        .filter(|a| !test_path_set.contains(&a.path))
        .map(|a| a.path.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let (adds, moved_test_paths) = match_test_moves(&changes);
    if !adds || non_test_paths.is_empty() {
        return Ok(Plan {
            base,
            base_tree,
            head_tree,
            tree: None,
            tests: vec![],
            test_paths,
            non_test_paths,
            moved_test_paths,
            judging: None,
        });
    }

    let tests: Vec<String> = changes
        .iter()
        .filter(|c| !c.deletes)
        .map(|c| c.path.clone())
        .collect();
    let tree = removal::tree_with(repo, &base, &changes.iter().collect::<Vec<_>>())?;
    let judging = removal::judging(repo, &base, &changes)?;
    Ok(Plan {
        base,
        base_tree,
        head_tree,
        tree: Some(tree),
        tests,
        test_paths,
        non_test_paths,
        moved_test_paths,
        judging,
    })
}

/// Read the exact tested tree, rejecting a revision unrelated to its head.
pub fn tree(repo: &Path, commit: &str, head: Option<&str>) -> Result<String> {
    let root = repo_root(repo)?;
    let repo = root.as_path();
    oid(commit)?;
    if let Some(head) = head {
        oid(head)?;
        git(repo, &["merge-base", "--is-ancestor", head, commit])?;
    }
    Ok(git(repo, &["rev-parse", &format!("{commit}^{{tree}}")])?
        .trim()
        .to_owned())
}

#[derive(serde::Deserialize, serde::Serialize)]
struct Job {
    result: String,
}

/// Summarise only job names and conclusions, excluding arbitrary outputs.
/// Empty, malformed and cancelled runs never produce evidence; skipped jobs
/// cannot turn a gate green.
pub fn summary(jobs: &str) -> Result<(super::make::Gate, String)> {
    let jobs: std::collections::BTreeMap<String, Job> = serde_json::from_str(jobs)?;
    if jobs.is_empty()
        || jobs.values().any(|j| {
            !matches!(
                j.result.as_str(),
                "success" | "failure" | "skipped" | "cancelled"
            )
        })
    {
        return Err("caller must name test jobs with Actions conclusions".into());
    }
    if jobs.values().any(|j| j.result == "cancelled") {
        return Err("cancelled runs attest nothing".into());
    }
    let result = if jobs.values().all(|j| j.result == "success") {
        super::make::Gate::Pass
    } else {
        super::make::Gate::Fail
    };
    Ok((result, serde_json::to_string(&jobs)?))
}

/// Authenticate the caller's CI wiring against its repository's reviewed
/// default branch. GitHub supplies the workflow identity; the signer supplies
/// this check, so a candidate cannot replace needs results or test invocations.
/// The entire .github tree is protected, including local reusable workflows
/// and actions that the caller can delegate to.
pub fn trusted_caller(
    repo: &Path,
    commit: &str,
    repository: &str,
    workflow_ref: &str,
    default_branch: &str,
) -> Result<()> {
    let root = repo_root(repo)?;
    let repo = root.as_path();
    oid(commit)?;
    let path = workflow_ref
        .strip_prefix(&format!("{repository}/"))
        .and_then(|s| s.rsplit_once('@').map(|(path, _)| path))
        .filter(|p| {
            p.starts_with(".github/workflows/") && (p.ends_with(".yml") || p.ends_with(".yaml"))
        })
        .ok_or("the caller must be a workflow in the candidate's repository")?;
    if path.split('/').any(|p| p == ".." || p.is_empty()) {
        return Err("invalid caller workflow path".into());
    }
    let trusted = format!("refs/remotes/origin/{default_branch}");
    // Validate the complete ref rather than allowing rev-parse expressions.
    git(repo, &["check-ref-format", &trusted])?;
    let trusted = git(repo, &["rev-parse", "--verify", &trusted])?
        .trim()
        .to_owned();
    oid(&trusted)?;
    git(repo, &["cat-file", "-e", &format!("{trusted}:{path}")])?;
    let ci_tree = |revision: &str| -> Result<String> {
        Ok(git(
            repo,
            &["rev-parse", "--verify", &format!("{revision}:.github")],
        )?
        .trim()
        .to_owned())
    };
    if ci_tree(commit)? != ci_tree(&trusted)? {
        return Err("candidate CI wiring differs from the reviewed default branch; caller results and negative commands cannot be trusted".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
