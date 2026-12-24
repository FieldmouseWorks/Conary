//! Markdown summaries, commit messages, and PR bodies for stateless
//! red-trunk rollbacks (`undo::since_green`).

use serde::{Deserialize, Serialize};

use super::{CulpritCommit, MARKER_PREFIX, Outcome, TRAILER_PREFIX, short};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RollbackMarker {
    trunk: String,
    green: String,
    green_tree: String,
    resulting_tree: String,
    commits: Vec<String>,
    prs: Vec<u64>,
    conflicts: bool,
}

pub(super) fn render_markdown(outcome: &Outcome) -> String {
    match outcome {
        Outcome::AlreadyGreen {
            repo,
            branch,
            trunk,
        } => format!(
            "### Conary Auto-Undo — Already Green\n\n`{repo}` `{branch}` (`{}`) is already green; no rollback needed.\n",
            short(trunk)
        ),
        Outcome::DryRun {
            repo,
            default_branch,
            trunk,
            green,
            green_tree,
            rollback_branch,
            failures,
            commits,
            prs,
        } => {
            let mut out = String::new();
            out.push_str("### Conary Auto-Undo — Dry Run\n\n");
            out.push_str(&format!(
                "- **Repo:** `{repo}` (`{default_branch}`)\n- **Red trunk:** `{}`\n- **Last green:** `{}` (tree `{}`)\n- **Planned branch:** `{rollback_branch}`\n",
                short(trunk),
                short(green),
                short(green_tree)
            ));
            append_details(&mut out, failures, commits, prs);
            out
        }
        Outcome::Opened {
            repo,
            default_branch,
            pr,
            url,
            rollback_branch,
            commit: _,
            trunk,
            green,
            green_tree,
            resulting_tree,
            failures,
            commits,
            prs,
            conflicts,
        } => {
            let mut out = String::new();
            if *conflicts {
                out.push_str(&format!(
                    "### Conary Auto-Undo — Opened PR #{pr} (Conflict Handoff Required)\n\n"
                ));
            } else {
                out.push_str(&format!("### Conary Auto-Undo — Opened PR #{pr}\n\n"));
            }
            let tree_line = if resulting_tree == green_tree {
                format!("`{}`", short(green_tree))
            } else {
                format!(
                    "`{}` (merged with concurrent trunk -> `{}`)",
                    short(green_tree),
                    short(resulting_tree)
                )
            };
            out.push_str(&format!(
                "- **PR:** {url}\n- **Repo:** `{repo}` (`{default_branch}`)\n- **Branch:** `{rollback_branch}`\n- **Red trunk:** `{}`\n- **Last green:** `{}` (tree {tree_line})\n- **Conflicts with live trunk:** `{conflicts}`\n",
                short(trunk),
                short(green),
            ));
            append_details(&mut out, failures, commits, prs);
            out
        }
        Outcome::Existing {
            pr,
            url,
            trunk,
            green,
            ..
        } => format!(
            "### Conary Auto-Undo — Existing PR #{pr}\n\nRollback PR {url} is already open for `{}` -> `{}`.\n",
            short(trunk),
            short(green)
        ),
        Outcome::AlreadyAttempted {
            pr,
            url,
            merged,
            trunk,
            green,
            ..
        } => format!(
            "### Conary Auto-Undo — Already Attempted (PR #{pr})\n\nRollback PR {url} for `{}` -> `{}` is already {}; skipping duplicate rollback.\n",
            short(trunk),
            short(green),
            if *merged { "merged" } else { "closed" }
        ),
    }
}

pub(super) fn build_commit_message(
    default_branch: &str,
    trunk: &str,
    green: &str,
    reason: &str,
    commits: &[CulpritCommit],
    prs: &[u64],
) -> String {
    let mut msg = format!(
        "undo: revert {default_branch} to {} after red CI\n\n{reason}\n\n",
        short(green)
    );
    if !prs.is_empty() {
        let pr_list = prs
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        msg.push_str(&format!("Reverted PRs: {pr_list}\n"));
    }
    msg.push_str("Reverted commits (newest first):\n");
    for c in commits {
        if c.subject.is_empty() {
            msg.push_str(&format!("- {}\n", short(&c.sha)));
        } else {
            msg.push_str(&format!("- {} {}\n", short(&c.sha), c.subject));
        }
    }
    msg.push_str(&format!("\n{TRAILER_PREFIX} {trunk} -> {green}\n"));
    msg
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_pr_body(
    reason: &str,
    default_branch: &str,
    trunk: &str,
    green: &str,
    green_tree: &str,
    resulting_tree: &str,
    failures: &[String],
    commits: &[CulpritCommit],
    prs: &[u64],
    conflicts: bool,
) -> String {
    let mut body = String::new();
    body.push_str(reason);
    body.push_str("\n\n");
    body.push_str(&format!(
        "| Field | Value |\n|---|---|\n| Branch | `{default_branch}` |\n| Red trunk | `{trunk}` |\n| Last green | `{green}` |\n| Target green tree | `{green_tree}` |\n| Resulting commit tree | `{resulting_tree}` |\n| Conflicts with live trunk | `{conflicts}` |\n"
    ));
    append_details(&mut body, failures, commits, prs);
    if conflicts {
        body.push_str("\n### Conflict handoff required\n\n");
        body.push_str(
            "Trunk advanced while preparing this rollback and conflicted with restoring the last green tree. Resolve the conflicts on this branch against live trunk (or land a forward fix) and close this PR if superseded.\n",
        );
    }
    let marker = RollbackMarker {
        trunk: trunk.to_owned(),
        green: green.to_owned(),
        green_tree: green_tree.to_owned(),
        resulting_tree: resulting_tree.to_owned(),
        commits: commits.iter().map(|c| c.sha.clone()).collect(),
        prs: prs.to_vec(),
        conflicts,
    };
    let json = serde_json::to_string(&marker).expect("rollback marker serializes");
    body.push_str(&format!("\n{MARKER_PREFIX}{json} -->\n"));
    body
}

fn append_details(out: &mut String, failures: &[String], commits: &[CulpritCommit], prs: &[u64]) {
    if !failures.is_empty() {
        out.push_str("\n**Failing checks on red trunk:**\n");
        for f in failures {
            out.push_str(&format!("- `{f}`\n"));
        }
    }
    if !prs.is_empty() {
        let list = prs
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("\n**Reverted PRs:** {list}\n"));
    }
    if !commits.is_empty() {
        out.push_str("\n**Reverted commits (newest first):**\n");
        for c in commits {
            let pr_suffix = if c.prs.is_empty() {
                String::new()
            } else {
                let list = c
                    .prs
                    .iter()
                    .map(|n| format!("#{n}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(" ({list})")
            };
            if c.subject.is_empty() {
                out.push_str(&format!("- `{}`{pr_suffix}\n", short(&c.sha)));
            } else {
                out.push_str(&format!("- `{}` {}{pr_suffix}\n", short(&c.sha), c.subject));
            }
        }
    }
}
